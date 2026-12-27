//! Reads XFS, the file system of Red Hat and its relatives, from a disk in a backup.
//!
//! A machine that ran during the backup has its newest changes only in the journal, and without
//! them a file could show the content of another one. So the journal is applied first, in memory.

use crate::disk::{take, u16_at as le16, u32_at as le32, u64_at as le64, Disk, Shared};
use crate::model::NodeKind;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::sync::Arc;

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(b[at..at + 2].try_into().unwrap())
}
fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}
fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

const SECTOR: u64 = 512;
/// Features of version 5 that do not get in the way of reading: file types, sparse inodes, a
/// second UUID, times after 2038, many extents, exchanged ranges, parents, metadata folders.
const KNOWN: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x20 | 0x40 | 0x80 | 0x100;
const NEEDS_REPAIR: u32 = 0x10;

/// A disk with changes that exist only in memory.
struct Patched {
    disk: Shared,
    sectors: BTreeMap<u64, Vec<u8>>,
}

impl Patched {
    fn write(&mut self, at: u64, data: &[u8]) -> io::Result<()> {
        let (mut at, mut data) = (at, data);
        while !data.is_empty() {
            let (sector, skip) = (at / SECTOR, (at % SECTOR) as usize);
            let n = data.len().min(SECTOR as usize - skip);
            let old = match self.sectors.entry(sector) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => e.insert(take(&*self.disk, sector * SECTOR, SECTOR as usize)?),
            };
            old[skip..skip + n].copy_from_slice(&data[..n]);
            at += n as u64;
            data = &data[n..];
        }
        Ok(())
    }
}

impl Disk for Patched {
    fn size(&self) -> u64 {
        self.disk.size()
    }

    fn read_at(&self, at: u64, out: &mut [u8]) -> io::Result<()> {
        self.disk.read_at(at, out)?;
        let end = at + out.len() as u64;
        for (sector, data) in self.sectors.range(at / SECTOR..end.div_ceil(SECTOR)) {
            let from = sector * SECTOR;
            let (a, b) = (from.max(at), (from + SECTOR).min(end));
            out[(a - at) as usize..(b - at) as usize].copy_from_slice(&data[(a - from) as usize..(b - from) as usize]);
        }
        Ok(())
    }
}

/// The parts of the superblock that matter.
struct Shape {
    block: u64,
    ag_blocks: u64,
    ag_block_bits: u32,
    ag_count: u64,
    inode: usize,
    inodes_per_block_bits: u32,
    dir_block: usize,
    root: u64,
    /// Version 5: checksums, bigger headers.
    v5: bool,
    /// Folder entries say what they are.
    types: bool,
    log_start: u64,
    log_blocks: u64,
    uuid: [u8; 16],
}

impl Shape {
    fn read(disk: &Shared) -> Result<Shape> {
        let b = take(&**disk, 0, 512)?;
        if !b.starts_with(b"XFSB") {
            bail!("it is not XFS");
        }
        let version = be16(&b, 100);
        let v5 = version & 0xf == 5;
        if !v5 && (version & 0xf != 4 || version & 0x2000 == 0) {
            bail!("this version of XFS is too old");
        }
        let incompatible = if v5 { be32(&b, 216) } else { 0 };
        if incompatible & NEEDS_REPAIR != 0 {
            bail!("this file system is damaged: XFS itself asks for a repair");
        }
        if incompatible & !KNOWN != 0 {
            bail!("this XFS uses features that cbr does not know ({:#x})", incompatible & !KNOWN);
        }
        let (block_bits, dir_bits) = (u32::from(b[120]), u32::from(b[192]));
        let s = Shape {
            block: be32(&b, 4).into(),
            ag_blocks: be32(&b, 84).into(),
            ag_block_bits: b[124].into(),
            ag_count: be32(&b, 88).into(),
            inode: be16(&b, 104).into(),
            inodes_per_block_bits: b[123].into(),
            dir_block: 1usize.checked_shl(block_bits + dir_bits).unwrap_or(0),
            root: be64(&b, 56),
            v5,
            types: if v5 { incompatible & 1 != 0 } else { version & 0x8000 != 0 && be32(&b, 200) & 0x200 != 0 },
            log_start: be64(&b, 48),
            log_blocks: be32(&b, 96).into(),
            uuid: b[32..48].try_into().unwrap(),
        };
        let sound = (9..=16).contains(&block_bits) && s.block == 1 << block_bits && dir_bits <= 7 && s.dir_block <= 1 << 16
            && (256..=2048).contains(&s.inode) && s.ag_block_bits <= 32 && s.inodes_per_block_bits <= 8 && s.ag_blocks > 0
            && s.ag_blocks <= 1 << s.ag_block_bits;
        if !sound {
            bail!("the superblock makes no sense");
        }
        Ok(s)
    }

    /// Place on the disk of a block number, which has the group in its upper bits.
    fn place(&self, block: u64) -> Result<u64> {
        let (group, within) = (block >> self.ag_block_bits, block & ((1 << self.ag_block_bits) - 1));
        if group >= self.ag_count || within >= self.ag_blocks {
            bail!("block {block} does not exist");
        }
        Ok((group * self.ag_blocks + within) * self.block)
    }
}

// ---- the journal ---------------------------------------------------------

mod log {
    use super::*;

    const RECORD: u32 = 0xfeed_babe;
    const CONTINUES: u8 = 4;
    const COMMIT: u8 = 2;
    const START: u8 = 1;
    const CONTINUED: u8 = 8;
    const END: u8 = 16;
    const UNMOUNT: u8 = 32;
    const CLIENT_TRANSACTION: u8 = 0x69;
    /// Eight buffers of 256 KiB can be on their way to the disk at once, in any order.
    const IN_FLIGHT: u64 = (8 * (256 << 10)) / SECTOR;
    /// More than any journal can have in use.
    const MAX_BLOCKS: u64 = (2u64 << 30) / SECTOR;

    pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
        const TABLE: [u32; 256] = {
            let mut t = [0; 256];
            let mut i = 0;
            while i < 256 {
                let (mut c, mut k) = (i as u32, 0);
                while k < 8 {
                    c = if c & 1 != 0 { c >> 1 ^ 0x82f6_3b78 } else { c >> 1 };
                    k += 1;
                }
                t[i] = c;
                i += 1;
            }
            t
        };
        for b in data {
            crc = crc >> 8 ^ TABLE[((crc ^ u32::from(*b)) & 0xff) as usize];
        }
        crc
    }

    /// The journal as a ring of sectors.
    struct Ring<'a> {
        disk: &'a Shared,
        at: u64,
        blocks: u64,
    }

    impl Ring<'_> {
        /// `count` sectors from `block` on, going around the end.
        fn read(&self, block: u64, count: u64) -> Result<Vec<u8>> {
            let first = count.min(self.blocks - block);
            let mut out = take(&**self.disk, self.at + block * SECTOR, (first * SECTOR) as usize)?;
            if count > first {
                out.extend(take(&**self.disk, self.at, ((count - first) * SECTOR) as usize)?);
            }
            Ok(out)
        }

        /// How often the ring had been around when this sector was written.
        fn cycle(&self, block: u64) -> Result<u32> {
            Ok(cycle_of(&self.read(block, 1)?))
        }
    }

    fn cycle_of(sector: &[u8]) -> u32 {
        if be32(sector, 0) == RECORD { be32(sector, 4) } else { be32(sector, 0) }
    }

    /// Where the next record would go: the sectors before are one round newer than those behind.
    fn head(r: &Ring) -> Result<(u64, u32)> {
        let newest = r.cycle(0)?;
        let (mut low, mut high) = (0, r.blocks); // low: newest round; high: not
        if r.cycle(r.blocks - 1)? == newest {
            low = r.blocks - 1;
        }
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            if r.cycle(middle)? == newest { low = middle } else { high = middle }
        }
        // Something later may have been written while something earlier was not.
        let look = IN_FLIGHT.min(r.blocks);
        let from = (high + r.blocks - look) % r.blocks;
        let window = r.read(from, look)?;
        for (i, s) in window.as_chunks::<512>().0.iter().enumerate() {
            let block = (from + i as u64) % r.blocks;
            let expected = if block < high { newest } else { newest.wrapping_sub(1) };
            if cycle_of(s) != expected && !(newest == 1 && block >= high) {
                return Ok((block, expected));
            }
        }
        Ok((high % r.blocks, newest))
    }

    struct Record {
        operations: u32,
        lsn: u64,
        tail: u64,
        /// In sectors, with its header.
        length: u64,
        data: Vec<u8>,
        /// Whether numbers of the machine itself are little endian.
        little: bool,
    }

    /// The record at `block`, or `None` if there is no complete one.
    fn record(r: &Ring, block: u64, shape: &Shape) -> Result<Option<Record>> {
        let mut head = r.read(block, 1)?;
        if be32(&head, 0) != RECORD || head[304..320] != shape.uuid && !shape.v5 {
            return Ok(None);
        }
        let (version, len, lsn) = (be32(&head, 8), u64::from(be32(&head, 12)), be64(&head, 16));
        if lsn & 0xffff_ffff != block || len > 1 << 20 {
            return Ok(None);
        }
        let buffer = u64::from(be32(&head, 320));
        let headers = if version & 2 != 0 && buffer > 32 << 10 { buffer.div_ceil(32 << 10).min(64) } else { 1 };
        let sectors = len.div_ceil(SECTOR);
        if headers + sectors > r.blocks {
            return Ok(None);
        }
        let mut data = r.read((block + headers) % r.blocks, sectors)?;
        let more = if headers > 1 { r.read((block + 1) % r.blocks, headers - 1)? } else { Vec::new() };
        let stored = le32(&head, 32);
        if stored != 0 {
            head[32..36].fill(0);
            // The length of the header depends on the kind of computer.
            let good = [328, 324].iter().any(|n| {
                let mut c = crc32c(!0, &head[..*n]);
                for h in more.as_chunks::<512>().0 {
                    c = crc32c(c, &h[..260]);
                }
                !crc32c(c, &data[..len as usize]) == stored
            });
            if !good {
                return Ok(None);
            }
        }
        // The first word of every sector was moved into the header.
        for (i, s) in data.as_chunks_mut::<512>().0.iter_mut().enumerate() {
            let word = match i / 64 {
                0 => head.get(44 + i * 4..48 + i * 4),
                n => more.get((n - 1) * SECTOR as usize + 4 + i % 64 * 4..).and_then(|w| w.get(..4)),
            };
            s[..4].copy_from_slice(word.context("the journal has a wrong header")?);
        }
        data.truncate(len as usize);
        Ok(Some(Record { operations: be32(&head, 40), lsn, tail: be64(&head, 24), length: headers + sectors, data, little: be32(&head, 300) == 1 }))
    }

    /// One change: a description, then the changed pieces.
    type Item = Vec<Vec<u8>>;

    #[derive(Default)]
    struct Transaction {
        items: Vec<Item>,
        began: bool,
    }

    impl Transaction {
        fn wanted(item: &Item) -> usize {
            item[0].get(2..4).map_or(0, |b| le16(b, 0).into())
        }

        fn add(&mut self, data: &[u8]) {
            if !self.began {
                self.began = true; // its header says nothing of use
                if data.starts_with(&0x5452_414eu32.to_le_bytes()) {
                    return;
                }
            }
            match self.items.last_mut() {
                Some(item) if item.len() < Self::wanted(item) => item.push(data.to_vec()),
                _ => self.items.push(vec![data.to_vec()]),
            }
        }

        fn go_on(&mut self, data: &[u8]) {
            if let Some(piece) = self.items.last_mut().and_then(|i| i.last_mut()) {
                piece.extend_from_slice(data);
            }
        }
    }

    const BUFFER: u16 = 0x123c;
    const INODE: u16 = 0x123b;

    /// Flags, first sector and length of a changed buffer.
    fn buffer(item: &Item) -> Option<(u16, u64, u16)> {
        let f = &item[0];
        (f.len() >= 20 && le16(f, 0) == BUFFER).then(|| (le16(f, 4), le64(f, 8), le16(f, 6)))
    }

    fn apply_buffer(item: &Item, to: &mut Patched) -> Result<()> {
        let f = &item[0];
        let (flags, sector, _) = buffer(item).context("wrong change")?;
        // Of these only the list of deleted files is changed: of no use here.
        if flags & 1 != 0 {
            return Ok(());
        }
        let words = (le32(f, 16) as usize).min((f.len() - 20) / 4);
        let set = |bit: usize| bit < words * 32 && le32(f, 20 + bit / 32 * 4) >> (bit % 32) & 1 != 0;
        let mut bit = 0;
        for piece in &item[1..] {
            while bit < words * 32 && !set(bit) {
                bit += 1;
            }
            let from = bit;
            while set(bit) && (bit - from) * 128 < piece.len() {
                bit += 1;
            }
            let n = ((bit - from) * 128).min(piece.len());
            to.write(sector.checked_mul(SECTOR).context("wrong place")? + from as u64 * 128, &piece[..n])?;
        }
        Ok(())
    }

    /// The journal has an inode with the byte order of the machine; on the disk it is big endian.
    fn turn(core: &mut [u8]) {
        let v3 = core.len() >= 176;
        let flags = if v3 { le64(core, 120) } else { 0 };
        let mut swap = |list: &[(usize, usize)]| list.iter().for_each(|(at, n)| if at + n <= core.len() { core[*at..at + n].reverse() });
        swap(&[(0, 2), (2, 2), (6, 2), (8, 4), (12, 4), (16, 4), (20, 2), (22, 2), (56, 8), (64, 8), (72, 4), (76, 4), (80, 2), (84, 4), (88, 2), (90, 2), (92, 4), (96, 4)]);
        swap(if flags & 1 << 4 != 0 { &[(24, 8)] } else { &[(30, 2)] });
        match flags & 1 << 3 != 0 {
            true => swap(&[(32, 8), (40, 8), (48, 8)]),
            false => swap(&[(32, 4), (36, 4), (40, 4), (44, 4), (48, 4), (52, 4)]),
        }
        if v3 {
            swap(&[(104, 8), (112, 8), (120, 8), (128, 4), (152, 8)]);
            if flags & 1 << 3 != 0 { swap(&[(144, 8)]) } else { swap(&[(144, 4), (148, 4)]) }
        }
    }

    fn apply_inode(item: &Item, shape: &Shape, to: &mut Patched) -> Result<()> {
        let f = &item[0];
        let (sector, offset) = match f.len() {
            56.. => (le64(f, 40), le32(f, 52)),
            52.. => (le64(f, 36), le32(f, 48)),
            _ => bail!("the journal has a wrong change of a file"),
        };
        let fields = le32(f, 4);
        let at = sector.checked_mul(SECTOR).and_then(|a| a.checked_add(offset.into())).context("wrong place")?;
        let Some(core) = item.get(1) else { return Ok(()) };
        let mut core = core.clone();
        if core.len() < 100 || le16(&core, 0) != 0x494e {
            bail!("the journal has a wrong description of a file");
        }
        turn(&mut core);
        let start = if core[4] >= 3 { 176 } else { 100 };
        core.truncate(start);
        // The list of deleted files and the checksum are not part of it.
        to.write(at, &core[..96])?;
        if start > 100 {
            to.write(at + 104, &core[104..])?;
        }
        let space = if core[82] != 0 { usize::from(core[82]) * 8 } else { shape.inode - start };
        let Some(fork) = item.get(2).filter(|_| fields & (2 | 4 | 8) != 0) else { return Ok(()) };
        let data = at + start as u64;
        if fields & 8 == 0 {
            to.write(data, &fork[..fork.len().min(space)])?;
            return Ok(());
        }
        // The root of a tree has a longer header in memory than on the disk.
        let header = if shape.v5 { 72 } else { 24 };
        if fork.len() < header {
            bail!("the journal has a wrong tree");
        }
        let count = usize::from(be16(fork, 6));
        let (from, on_disk) = ((fork.len() - header) / 16, (space - 4) / 16);
        if count > from.min(on_disk) {
            bail!("the journal has a wrong tree");
        }
        to.write(data, &fork[4..8])?;
        to.write(data + 4, &fork[header..header + count * 8])?;
        to.write(data + 4 + on_disk as u64 * 8, &fork[header + from * 8..][..count * 8])?;
        Ok(())
    }

    /// Apply what the journal knows and the disk does not. Returns the number of transactions.
    pub fn replay(shape: &Shape, to: &mut Patched) -> Result<usize> {
        if shape.log_start == 0 {
            bail!("its journal is on another disk");
        }
        let disk = to.disk.clone();
        let ring = Ring { disk: &disk, at: shape.place(shape.log_start)?, blocks: shape.log_blocks * shape.block / SECTOR };
        if ring.blocks < 16 || ring.blocks > MAX_BLOCKS {
            bail!("the journal has a wrong size");
        }
        let (head, cycle) = head(&ring)?;
        if cycle == 0 {
            return Ok(0); // never used
        }
        // The last record before the head tells where to begin.
        let look = (IN_FLIGHT * 2).min(ring.blocks);
        let from = (head + ring.blocks - look) % ring.blocks;
        let window = ring.read(from, look)?;
        let mut last = None;
        for i in (0..look).rev() {
            if be32(&window, (i * SECTOR) as usize) == RECORD {
                last = record(&ring, (from + i) % ring.blocks, shape)?;
                if last.is_some() {
                    break;
                }
            }
        }
        let last = last.context("the journal has no beginning")?;
        // Tidily switched off: a single note says so.
        if last.operations == 1 && last.data.get(9).is_some_and(|f| f & UNMOUNT != 0) {
            return Ok(0);
        }

        let mut open: HashMap<u32, Transaction> = HashMap::new();
        let mut done: Vec<Transaction> = Vec::new();
        let (mut at, mut lsn) = (last.tail & 0xffff_ffff, last.tail);
        let mut seen = 0;
        while lsn <= last.lsn {
            if at >= ring.blocks || seen > ring.blocks {
                bail!("the journal is damaged");
            }
            let r = record(&ring, at, shape)?.context("the journal is damaged")?;
            if !r.little {
                bail!("the journal is from another kind of computer");
            }
            if r.lsn < lsn {
                bail!("the journal is damaged");
            }
            let mut rest = &r.data[..];
            for _ in 0..r.operations {
                let Some((op, more)) = rest.split_at_checked(12) else { bail!("the journal ends in the middle") };
                let (id, len, client, flags) = (be32(op, 0), be32(op, 4) as usize, op[8], op[9]);
                let Some((data, more)) = more.split_at_checked(len) else { bail!("the journal ends in the middle") };
                rest = more;
                if client != CLIENT_TRANSACTION || flags & UNMOUNT != 0 {
                    continue;
                }
                if flags & START != 0 {
                    open.insert(id, Transaction::default());
                }
                // Those that began before the tail are on the disk already.
                let Some(t) = open.get_mut(&id) else { continue };
                if flags & COMMIT != 0 {
                    done.extend(open.remove(&id));
                } else if flags & CONTINUED != 0 {
                    t.go_on(data);
                } else if len > 0 || flags & (CONTINUES | END) != 0 {
                    t.add(data);
                }
            }
            seen += r.length;
            at = (at + r.length) % ring.blocks;
            lsn = r.lsn + 1;
            if r.lsn == last.lsn {
                break;
            }
        }

        // A buffer that was given up later may hold the data of a file now.
        let mut given_up: HashMap<(u64, u16), usize> = HashMap::new();
        for (flags, sector, len) in done.iter().flat_map(|t| &t.items).filter_map(buffer) {
            if flags & 2 != 0 {
                *given_up.entry((sector, len)).or_default() += 1;
            }
        }
        for t in &done {
            // Inodes after the buffers they are in.
            for item in &t.items {
                let Some((flags, sector, len)) = buffer(item) else { continue };
                match given_up.get_mut(&(sector, len)) {
                    Some(n) => {
                        if flags & 2 != 0 {
                            *n -= 1;
                            if *n == 0 {
                                given_up.remove(&(sector, len));
                            }
                        }
                    }
                    None => apply_buffer(item, to)?,
                }
            }
            for item in t.items.iter().filter(|i| i[0].len() >= 2 && le16(&i[0], 0) == INODE) {
                let sector = if item[0].len() >= 56 { (le64(&item[0], 40), le32(&item[0], 48)) } else { (0, 0) };
                if !given_up.contains_key(&(sector.0, sector.1 as u16)) {
                    apply_inode(item, shape, to)?;
                }
            }
        }
        Ok(done.len())
    }
}

// ---- files and folders ---------------------------------------------------

pub struct Xfs {
    disk: Shared,
    shape: Shape,
}

pub struct Inode {
    number: u64,
    mode: u16,
    pub size: u64,
    pub mtime: i64,
    format: u8,
    realtime: bool,
    extents: u64,
    /// The data itself, a list of extents, or the root of a tree of them.
    fork: Vec<u8>,
}

impl Inode {
    /// `None`: a device or the like.
    pub fn kind(&self) -> Option<NodeKind> {
        match self.mode & 0xf000 {
            0x4000 => Some(NodeKind::Dir),
            0x8000 => Some(NodeKind::File),
            0xa000 => Some(NodeKind::Symlink),
            _ => None,
        }
    }
}

/// Part of a file: where it is in the file and on the disk, in blocks.
#[derive(Clone, Copy)]
struct Extent {
    from: u64,
    block: u64,
    count: u64,
    /// Reserved but never written: reads as zeroes.
    empty: bool,
}

fn extent(b: &[u8]) -> Extent {
    let (a, b) = (be64(b, 0), be64(b, 8));
    Extent { from: (a & !(1 << 63)) >> 9, block: (a & 0x1ff) << 43 | b >> 21, count: b & 0x1f_ffff, empty: a >> 63 != 0 }
}

impl Xfs {
    pub fn open(disk: Shared) -> Result<Xfs> {
        let mut shape = Shape::read(&disk)?;
        let mut patched = Patched { disk: disk.clone(), sectors: BTreeMap::new() };
        let count = log::replay(&shape, &mut patched).context("reading the journal")?;
        let disk = match patched.sectors.is_empty() {
            true => disk,
            false => Arc::new(patched) as Shared,
        };
        if count > 0 {
            tracing::debug!("applied {count} transactions of the journal");
            shape = Shape::read(&disk)?;
        }
        Ok(Xfs { disk, shape })
    }

    fn inode(&self, number: u64) -> Result<Inode> {
        let s = &self.shape;
        let within = number & ((1 << s.inodes_per_block_bits) - 1);
        let at = s.place(number >> s.inodes_per_block_bits)? + within * s.inode as u64;
        let b = take(&*self.disk, at, s.inode)?;
        let v3 = b[4] >= 3;
        if be16(&b, 0) != 0x494e || (v3 && be64(&b, 152) != number) {
            bail!("the description of file number {number} is damaged");
        }
        let (start, flags) = if v3 { (176, be64(&b, 120)) } else { (100, 0) };
        let space = if b[82] != 0 { usize::from(b[82]) * 8 } else { s.inode - start };
        let mtime = match flags & 1 << 3 != 0 {
            true => (be64(&b, 40) / 1_000_000_000) as i64 - (1 << 31),
            false => i64::from(be32(&b, 40) as i32),
        };
        Ok(Inode {
            number,
            mode: be16(&b, 2),
            size: be64(&b, 56),
            mtime,
            format: b[5],
            realtime: be16(&b, 90) & 1 != 0,
            extents: if flags & 1 << 4 != 0 { be64(&b, 24) } else { be32(&b, 76).into() },
            fork: b.get(start..start + space).context("a file description is damaged")?.to_vec(),
        })
    }

    fn extents(&self, i: &Inode) -> Result<Vec<Extent>> {
        let damaged = || format!("the block list of file number {} is damaged", i.number);
        let mut out = Vec::new();
        match i.format {
            2 => {
                let list = usize::try_from(i.extents).ok().and_then(|n| i.fork.get(..n.checked_mul(16)?)).with_context(damaged)?;
                out.extend(list.as_chunks::<16>().0.iter().map(|b| extent(b)));
            }
            3 => {
                let (level, count, max) = (be16(&i.fork, 0), usize::from(be16(&i.fork, 2)), (i.fork.len() - 4) / 16);
                if count > max || level == 0 || level > 9 {
                    bail!(damaged());
                }
                for n in 0..count {
                    self.tree(be64(&i.fork, 4 + max * 8 + n * 8), level - 1, i, &mut out).with_context(damaged)?;
                }
            }
            _ => bail!(damaged()),
        }
        if out.len() as u64 != i.extents || out.windows(2).any(|w| w[0].from + w[0].count > w[1].from) {
            bail!(damaged());
        }
        Ok(out)
    }

    fn tree(&self, block: u64, level: u16, i: &Inode, out: &mut Vec<Extent>) -> Result<()> {
        let b = take(&*self.disk, self.shape.place(block)?, self.shape.block as usize)?;
        let (magic, header) = if self.shape.v5 { (b"BMA3", 72) } else { (b"BMAP", 24) };
        let (count, max) = (usize::from(be16(&b, 6)), (b.len() - header) / 16);
        if !b.starts_with(magic) || be16(&b, 4) != level || count > max || (self.shape.v5 && be64(&b, 56) != i.number) {
            bail!("wrong block {block}");
        }
        if level == 0 {
            out.extend(b[header..header + count * 16].as_chunks::<16>().0.iter().map(|b| extent(b)));
            if out.len() as u64 > i.extents {
                bail!("too many parts");
            }
            return Ok(());
        }
        (0..count).try_for_each(|n| self.tree(be64(&b, header + max * 8 + n * 8), level - 1, i, out))
    }

    /// The entries of a folder.
    pub fn list(&self, dir: &Inode) -> Result<Vec<(String, Inode)>> {
        let names = self.names(dir)?;
        names.into_iter().map(|(name, number)| Ok((String::from_utf8_lossy(&name).into_owned(), self.inode(number)?))).collect()
    }

    fn names(&self, dir: &Inode) -> Result<Vec<(Vec<u8>, u64)>> {
        if dir.kind() != Some(NodeKind::Dir) {
            bail!("it is not a folder");
        }
        let damaged = || format!("folder number {} is damaged", dir.number);
        let extra = usize::from(self.shape.types);
        let mut out = Vec::new();
        if dir.format == 1 {
            // Small folders are inside their own description.
            let b = dir.fork.get(..dir.size as usize).with_context(damaged)?;
            let (count, wide) = (*b.first().with_context(damaged)?, b.get(1).is_some_and(|n| *n > 0));
            let id = if wide { 8 } else { 4 };
            let mut at = 2 + id;
            for _ in 0..count {
                let len = usize::from(*b.get(at).with_context(damaged)?);
                let e = b.get(at + 3..at + 3 + len + extra + id).with_context(damaged)?;
                let number = &e[len + extra..];
                out.push((e[..len].to_vec(), if wide { be64(number, 0) } else { be32(number, 0).into() }));
                at += 3 + len + extra + id;
            }
            return Ok(out);
        }
        let (size, block) = (self.shape.dir_block, self.shape.block);
        let header = if self.shape.v5 { 64 } else { 16 };
        // Entries come first; what is behind 32 GiB only helps to find them.
        let extents: Vec<Extent> = self.extents(dir)?.into_iter().filter(|e| e.from * block < 32 << 30).collect();
        let per = size as u64 / block;
        let mut starts: Vec<u64> = extents.iter().flat_map(|e| e.from..e.from + e.count).map(|b| b / per).collect();
        starts.dedup();
        for start in starts {
            let mut b = Vec::with_capacity(size);
            for n in start * per..(start + 1) * per {
                let e = extents.iter().find(|e| (e.from..e.from + e.count).contains(&n)).with_context(damaged)?;
                b.extend(take(&*self.disk, self.shape.place(e.block + (n - e.from))?, block as usize)?);
            }
            let end = match &b[..4] {
                b"XD2D" | b"XDD3" => size,
                b"XD2B" | b"XDB3" => (size - 8).checked_sub(be32(&b, size - 8) as usize * 8).with_context(damaged)?,
                _ => bail!(damaged()),
            };
            let mut at = header;
            while at + 8 <= end {
                if be16(&b, at) == 0xffff {
                    let len = usize::from(be16(&b, at + 2));
                    if len < 8 || len % 8 != 0 {
                        bail!(damaged());
                    }
                    at += len;
                    continue;
                }
                let len = usize::from(*b.get(at + 8).with_context(damaged)?);
                let next = (at + 9 + len + extra + 2).next_multiple_of(8);
                if len == 0 || next > end {
                    bail!(damaged());
                }
                let name = &b[at + 9..at + 9 + len];
                if name != b"." && name != b".." {
                    out.push((name.to_vec(), be64(&b, at)));
                }
                at = next;
            }
        }
        Ok(out)
    }

    pub fn find<'a>(&self, path: impl Iterator<Item = &'a str>) -> Result<Inode> {
        let mut at = self.inode(self.shape.root)?;
        for p in path {
            let names = self.names(&at)?;
            let (_, number) = names.iter().find(|(n, _)| String::from_utf8_lossy(n) == p).with_context(|| format!("there is no '{p}'"))?;
            at = self.inode(*number)?;
        }
        Ok(at)
    }

    /// Write the content of a file; returns its size.
    pub fn copy(&self, file: &Inode, to: &mut dyn Write) -> Result<u64> {
        if file.kind() != Some(NodeKind::File) {
            bail!("it is not a file");
        }
        if file.realtime {
            bail!("it is on a realtime device; restore the machine to read it");
        }
        let block = self.shape.block;
        let zeroes = vec![0; 256 << 10];
        let gap = |to: &mut dyn Write, mut n: u64| -> Result<()> {
            while n > 0 {
                let now = n.min(zeroes.len() as u64);
                to.write_all(&zeroes[..now as usize])?;
                n -= now;
            }
            Ok(())
        };
        let mut done = 0;
        for e in self.extents(file)? {
            let start = e.from * block;
            if start >= file.size {
                break; // space kept for later
            }
            gap(to, start - done)?;
            let len = (e.count * block).min(file.size - start);
            if e.empty {
                gap(to, len)?;
            } else {
                let at = self.shape.place(e.block)?;
                let mut n = 0;
                while n < len {
                    let now = (len - n).min(1 << 20);
                    to.write_all(&take(&*self.disk, at + n, now as usize)?)?;
                    n += now;
                }
            }
            done = start + len;
        }
        gap(to, file.size - done)?;
        Ok(file.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file system of 320 MB that a Linux kernel left after a crash: many changes are only in
    /// its journal. Only the blocks of 1 KiB that are not empty.
    struct Crashed(HashMap<u64, Vec<u8>>);

    impl Crashed {
        fn load() -> Crashed {
            let all = miniz_oxide::inflate::decompress_to_vec_zlib(include_bytes!("../tests/data/xfs-after-a-crash.z")).unwrap();
            Crashed(all.as_chunks::<1028>().0.iter().map(|b| (le32(b, 0).into(), b[4..].to_vec())).collect())
        }
    }

    impl Disk for Crashed {
        fn size(&self) -> u64 {
            320 << 20
        }
        fn read_at(&self, at: u64, out: &mut [u8]) -> io::Result<()> {
            if at + out.len() as u64 > self.size() {
                return Err(io::Error::other("behind the end"));
            }
            let mut done = 0;
            while done < out.len() {
                let now = at + done as u64;
                let from = (now % 1024) as usize;
                let n = (1024 - from).min(out.len() - done);
                match self.0.get(&(now / 1024)) {
                    Some(d) => out[done..done + n].copy_from_slice(&d[from..from + n]),
                    None => out[done..done + n].fill(0),
                }
                done += n;
            }
            Ok(())
        }
    }

    fn all(fs: &Xfs, dir: &Inode, path: &str, depth: usize, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
        for (name, i) in fs.list(dir)? {
            let path = format!("{path}/{name}");
            match i.kind() {
                Some(NodeKind::Dir) if depth < 9 => all(fs, &i, &path, depth + 1, out)?,
                Some(NodeKind::File) if i.size < 1 << 21 => {
                    let mut data = Vec::new();
                    fs.copy(&i, &mut data)?;
                    out.push((path, data));
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[test]
    fn reads_what_was_only_in_the_journal() {
        let fs = Xfs::open(Arc::new(Crashed::load())).unwrap();
        let mut found = Vec::new();
        all(&fs, &fs.find([].into_iter()).unwrap(), "", 0, &mut found).unwrap();
        let get = |p: &str| found.iter().find(|(n, _)| n == p).map(|(_, d)| d.clone());
        assert_eq!(get("/etc/hosts").unwrap(), b"new\n");
        assert_eq!(get("/Grüße/ä").unwrap(), b"x\n");
        assert_eq!(get("/moved").unwrap(), b"text\n".repeat(4000));
        assert!(get("/text").is_none() && get("/many/file-7").is_none());
        // 90 pieces with holes between them.
        let frag = get("/frag").unwrap();
        assert_eq!(frag.len(), 90 * 8192 + 1024);
        assert!(frag.iter().enumerate().all(|(i, b)| *b as usize == if i % 8192 < 1024 { i / 8192 } else { 0 }));
        assert_eq!(found.iter().filter(|(n, _)| n.starts_with("/many/")).count(), 129);
        assert_eq!(get("/many/file-130").unwrap(), b"130\n");
        assert!(fs.find(["link"].into_iter()).unwrap().kind() == Some(NodeKind::Symlink));
    }

    #[test]
    fn damage_is_an_error_and_not_a_crash() {
        let good = Crashed::load();
        // Not the superblock: with it damaged there is little to see.
        let mut blocks: Vec<u64> = good.0.keys().copied().filter(|b| *b > 0).collect();
        blocks.sort();
        let mut x = 88172645463325252u64;
        let mut random = |n: u64| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x % n };
        let good = Arc::new(good);
        for _ in 0..150 {
            let mut p = Patched { disk: good.clone(), sectors: BTreeMap::new() };
            for _ in 0..12 {
                let at = blocks[random(blocks.len() as u64) as usize] * 1024 + random(256) * 4;
                p.write(at, &(random(1 << 32) as u32 >> random(32)).to_be_bytes()).unwrap();
            }
            let begun = std::time::Instant::now();
            if let Ok(fs) = Xfs::open(Arc::new(p)) {
                let _ = fs.find([].into_iter()).and_then(|root| all(&fs, &root, "", 0, &mut Vec::new()));
            }
            assert!(begun.elapsed().as_secs() < 20, "endless work");
        }
    }

    #[test]
    fn checksum() {
        assert_eq!(!log::crc32c(!0, b"123456789"), 0xe306_9283);
    }

    #[test]
    fn changes_in_memory() {
        let mut p = Patched { disk: Arc::new(crate::disk::tests::Memory(vec![1; 4096])), sectors: BTreeMap::new() };
        p.write(1000, &[2; 600]).unwrap();
        let all = take(&p, 0, 4096).unwrap();
        assert!(all.iter().enumerate().all(|(i, b)| *b == if (1000..1600).contains(&i) { 2 } else { 1 }));
        assert_eq!(take(&p, 1598, 4).unwrap(), [2, 2, 1, 1]);
    }
}

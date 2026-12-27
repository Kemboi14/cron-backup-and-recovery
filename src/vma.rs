//! Proxmox archives (VMA): all disks of a machine in one stream, in pieces of any order. cbr
//! stores a table of the pieces next to the archive, because finding them means reading it all.

use crate::disk::{take, Cursor, Disk, Shared};
use anyhow::{bail, Context, Result};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

const HEAD: usize = 12288;
const EXTENT: usize = 512;
const CLUSTER: u64 = 64 << 10;
const BLOCK: u64 = 4096;
/// Not in the archive. Even empty clusters are mentioned in a complete one.
const MISSING: u64 = u64::MAX;
const PER_EXTENT: usize = 59;
/// The table of 2 TiB in full disks. Without a table the archive is searched when it is opened.
const MAX_TABLE: usize = 256 << 20;

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(b[at..at + 2].try_into().unwrap())
}
fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}
fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

/// Length of the whole header, from its beginning.
fn head_len(b: &[u8]) -> Option<usize> {
    let len = be32(b, 56) as usize;
    (b.starts_with(b"VMA\0") && be32(b, 4) == 1 && (HEAD..=64 << 20).contains(&len) && len.is_multiple_of(512)).then_some(len)
}

/// Bytes of data behind the header of an extent.
fn extent_len(b: &[u8]) -> Option<u64> {
    let blocks = u64::from(be16(b, 6));
    (b.starts_with(b"VMAE") && blocks <= PER_EXTENT as u64 * 16).then_some(blocks * BLOCK)
}

/// Passes an archive on, and keeps its headers: they are the table.
pub struct Indexer<R> {
    from: R,
    table: Vec<u8>,
    /// Bytes of the current header that are still missing, and data to pass over before the next.
    missing: usize,
    skip: u64,
    first: bool,
    good: bool,
}

impl<R: Read> Indexer<R> {
    pub fn new(from: R) -> Self {
        Indexer { from, table: Vec::new(), missing: HEAD, skip: 0, first: true, good: true }
    }

    /// The table, if this was a complete archive.
    pub fn table(self) -> Option<Vec<u8>> {
        (self.good && !self.first && self.skip == 0 && self.missing == EXTENT).then_some(self.table)
    }

    fn see(&mut self, mut data: &[u8]) {
        while self.good && !data.is_empty() {
            if self.skip > 0 {
                let n = self.skip.min(data.len() as u64);
                self.skip -= n;
                data = &data[n as usize..];
                continue;
            }
            let n = self.missing.min(data.len());
            self.table.extend_from_slice(&data[..n]);
            self.missing -= n;
            data = &data[n..];
            if self.missing > 0 {
                continue;
            }
            if self.first {
                match head_len(&self.table) {
                    Some(len) if len > self.table.len() => self.missing = len - self.table.len(),
                    Some(_) => (self.first, self.missing) = (false, EXTENT),
                    None => self.good = false,
                }
            } else {
                match extent_len(&self.table[self.table.len() - EXTENT..]) {
                    Some(len) => (self.skip, self.missing) = (len, EXTENT),
                    None => self.good = false,
                }
            }
            self.good &= self.table.len() <= MAX_TABLE;
        }
        if !self.good {
            self.table = Vec::new();
        }
    }
}

impl<R: Read> Read for Indexer<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.from.read(out)?;
        self.see(&out[..n]);
        Ok(n)
    }
}

/// One disk in an archive.
struct Part {
    file: Shared,
    size: u64,
    /// For each 64 KiB: the place in the archive in units of 512 bytes, and in the upper 16 bits
    /// which 4 KiB blocks are there. The others are zero.
    clusters: Vec<u64>,
}

impl Disk for Part {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, at: u64, out: &mut [u8]) -> io::Result<()> {
        if at.checked_add(out.len() as u64).is_none_or(|end| end > self.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "read behind the end of the disk"));
        }
        let (mut at, mut out) = (at, out);
        while !out.is_empty() {
            let entry = self.clusters[(at / CLUSTER) as usize];
            let (mask, start) = ((entry >> 48) as u16, (entry & 0xffff_ffff_ffff) * 512);
            let first = (at % CLUSTER / BLOCK) as u32;
            let stored = |b: u32| mask >> b & 1 != 0;
            // As many blocks as are of the same sort.
            let mut last = first + 1;
            while last < 16 && stored(last) == stored(first) && u64::from(last - first) * BLOCK < out.len() as u64 + at % BLOCK {
                last += 1;
            }
            let n = (u64::from(last) * BLOCK - at % CLUSTER).min(out.len() as u64) as usize;
            let (now, rest) = out.split_at_mut(n);
            if stored(first) {
                let before = u64::from((mask & ((1u32 << first) - 1) as u16).count_ones());
                self.file.read_at(start + before * BLOCK + at % BLOCK, now)?;
            } else {
                now.fill(0);
            }
            at += n as u64;
            out = rest;
        }
        Ok(())
    }
}

/// Text or data that the header points to.
fn blob(head: &[u8], pointer: u32) -> Option<&[u8]> {
    let at = (be32(head, 48) as usize).checked_add(pointer as usize)?;
    let len = u16::from_le_bytes(head.get(at..at.checked_add(2)?)?.try_into().unwrap()) as usize;
    head.get(at + 2..at + 2 + len)
}

fn text(head: &[u8], pointer: u32) -> String {
    String::from_utf8_lossy(blob(head, pointer).unwrap_or_default()).trim_end_matches('\0').to_string()
}

/// The disks in an archive, the one it starts from first. `table`: what [`Indexer`] found.
pub fn open(file: Shared, table: Option<Shared>) -> Result<Vec<(String, Shared)>> {
    let start = take(&*file, 0, HEAD.min(file.size() as usize))?;
    if start.len() < HEAD {
        bail!("it is not a complete Proxmox archive");
    }
    let len = head_len(&start).context("it is not a Proxmox archive that cbr knows")?;
    let head = take(&*file, 0, len)?;

    let mut disks: Vec<(u8, String, u64, Vec<u64>)> = Vec::new();
    for id in 1..=255u8 {
        let at = 4096 + usize::from(id) * 32;
        let size = be64(&head, at + 8);
        let name = text(&head, be32(&head, at));
        let name = name.strip_prefix("drive-").unwrap_or(&name).to_string();
        // Not disks: memory, and the settings of UEFI and TPM.
        if size == 0 || ["vmstate", "efidisk", "tpmstate"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        if size > 256 << 40 {
            bail!("the disk {name} has an impossible size");
        }
        disks.push((id, name, size, vec![MISSING; size.div_ceil(CLUSTER) as usize]));
    }

    let mut table = match table {
        Some(t) => Some(io::BufReader::with_capacity(1 << 20, { let mut c = Cursor::new(t); c.seek(SeekFrom::Start(len as u64))?; c })),
        None => {
            tracing::info!("this archive has no table yet, so all of it is searched once to open it");
            None
        }
    };
    let mut at = len as u64;
    while at < file.size() {
        let mut e = [0; EXTENT];
        match &mut table {
            Some(t) => t.read_exact(&mut e).context("the table of the archive is too short")?,
            None => file.read_at(at, &mut e)?,
        }
        let data = extent_len(&e).with_context(|| format!("the archive is damaged at {at}"))?;
        at += EXTENT as u64;
        let end = at + data;
        for i in 0..PER_EXTENT {
            let info = be64(&e, 40 + i * 8);
            let (mask, id, cluster) = ((info >> 48) as u16, (info >> 32) as u8, info as u32 as usize);
            if id == 0 {
                continue;
            }
            if let Some(slot) = disks.iter_mut().find(|d| d.0 == id).and_then(|d| d.3.get_mut(cluster)) {
                *slot = (u64::from(mask) << 48) | (at / 512);
            }
            at += u64::from(mask.count_ones()) * BLOCK;
        }
        if at != end || end > file.size() {
            bail!("the archive is damaged at {end}");
        }
    }

    if let Some(d) = disks.iter().find(|d| d.3.contains(&MISSING)) {
        bail!("the archive is not complete: parts of the disk {} are missing", d.1);
    }

    let mut order = Vec::new();
    for i in 0..256 {
        if text(&head, be32(&head, 2044 + i * 4)) == "qemu-server.conf" {
            order = boot_order(&String::from_utf8_lossy(blob(&head, be32(&head, 3068 + i * 4)).unwrap_or_default()));
        }
    }
    disks.sort_by_key(|d| order.iter().position(|o| *o == d.1).unwrap_or(usize::MAX));
    Ok(disks.into_iter().map(|(_, name, size, clusters)| (name, Arc::new(Part { file: file.clone(), size, clusters }) as Shared)).collect())
}

/// Names of the disks a machine starts from, as in "boot: order=scsi0;net0" or "bootdisk: scsi0".
fn boot_order(config: &str) -> Vec<String> {
    // Snapshots follow in sections of their own.
    let lines = || config.lines().take_while(|l| !l.starts_with('['));
    let boot = lines().find_map(|l| l.strip_prefix("boot:")).and_then(|b| b.split(',').find_map(|p| p.trim().strip_prefix("order=").map(String::from)));
    let list = boot.or_else(|| lines().find_map(|l| l.strip_prefix("bootdisk:")).map(|b| b.trim().to_string())).unwrap_or_default();
    list.split(';').filter(|s| !s.is_empty()).map(String::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::tests::Memory;

    /// Two disks with their clusters mixed, blocks left out, and memory in between.
    fn archive() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut names = vec![0u8]; // the first byte is not used
        let mut add = |t: &[u8]| {
            let at = names.len() as u32;
            names.extend((t.len() as u16).to_le_bytes());
            names.extend(t);
            at
        };
        let (a, b, m) = (add(b"drive-scsi0\0"), add(b"drive-virtio1\0"), add(b"vmstate\0"));
        let (cn, cd) = (add(b"qemu-server.conf\0"), add(b"boot: cd,order=virtio1;scsi0\nname: x\n[snap]\nbootdisk: y\n"));
        names.resize(names.len().next_multiple_of(512), 0);
        let mut h = vec![0; HEAD];
        h[..4].copy_from_slice(b"VMA\0");
        h[7] = 1;
        let mut put = |at: usize, v: &[u8]| h[at..at + v.len()].copy_from_slice(v);
        put(48, &(HEAD as u32).to_be_bytes());
        put(56, &((HEAD + names.len()) as u32).to_be_bytes());
        put(2044, &cn.to_be_bytes());
        put(3068, &cd.to_be_bytes());
        let sizes = [(1, a, 200_000u64), (2, b, 65536), (3, m, 70_000)];
        for (id, name, size) in sizes {
            put(4096 + id * 32, &name.to_be_bytes());
            put(4096 + id * 32 + 8, &size.to_be_bytes());
        }
        h.extend(names);
        let mut disks = [vec![0u8; 65536 * 4], vec![0u8; 65536]];
        for (extent, list) in [vec![(1u64, 2u64, 0xffffu64), (3, 0, 3), (2, 0, 0b1001)], vec![(1, 0, 0x8001), (1, 1, 0), (1, 3, 0xf)]].iter().enumerate() {
            let mut e = vec![0; EXTENT];
            e[..4].copy_from_slice(b"VMAE");
            let mut data = Vec::new();
            for (i, (dev, cluster, mask)) in list.iter().enumerate() {
                e[40 + i * 8..48 + i * 8].copy_from_slice(&(mask << 48 | dev << 32 | cluster).to_be_bytes());
                for b in (0..16).filter(|b| mask >> b & 1 != 0) {
                    let fill = vec![(extent * 100 + i * 20 + b + 1) as u8; 4096];
                    if *dev < 3 {
                        let at = *cluster as usize * 65536 + b * 4096;
                        disks[*dev as usize - 1][at..at + 4096].copy_from_slice(&fill);
                    }
                    data.extend(fill);
                }
            }
            e[6..8].copy_from_slice(&((data.len() / 4096) as u16).to_be_bytes());
            h.extend(e);
            h.extend(data);
        }
        let [mut a, b] = disks;
        a.truncate(200_000);
        (h, a, b)
    }

    #[test]
    fn opens_archives_with_and_without_a_table() {
        let (file, a, b) = archive();
        let mut seen = Vec::new();
        let mut indexer = Indexer::new(&file[..]);
        let mut buf = [0; 777];
        loop {
            let n = indexer.read(&mut buf).unwrap();
            if n == 0 { break }
            seen.extend_from_slice(&buf[..n]);
        }
        assert!(seen == file);
        let table = indexer.table().expect("a table");
        assert!(table.len() < 14_000);
        for table in [None, Some(Arc::new(Memory(table)) as Shared)] {
            let disks = open(Arc::new(Memory(file.clone())), table).unwrap();
            assert_eq!(disks.iter().map(|d| d.0.as_str()).collect::<Vec<_>>(), ["virtio1", "scsi0"], "boot order");
            assert!(take(&*disks[0].1, 0, 65536).unwrap() == b);
            assert!(take(&*disks[1].1, 0, 200_000).unwrap() == a);
            for (at, len) in [(0, 1), (4095, 2), (61_000, 9000), (131_071, 66_000), (199_999, 1)] {
                assert!(take(&*disks[1].1, at, len).unwrap() == a[at as usize..at as usize + len], "{at}");
            }
            assert!(take(&*disks[1].1, 199_999, 2).is_err());
        }
    }

    #[test]
    fn damaged_archives_are_refused() {
        let (file, ..) = archive();
        for cut in [100, HEAD, file.len() - 1, file.len() - 5000] {
            assert!(open(Arc::new(Memory(file[..cut].to_vec())), None).is_err(), "{cut}");
        }
        // Cut between two extents.
        let second = file.windows(4).rposition(|w| w == b"VMAE").unwrap();
        let e = open(Arc::new(Memory(file[..second].to_vec())), None).err().unwrap();
        assert!(e.to_string().contains("not complete"), "{e}");
        let mut i = Indexer::new(&file[..file.len() - 1]);
        io::copy(&mut i, &mut io::sink()).unwrap();
        assert!(i.table().is_none());
        let mut i = Indexer::new(&b"something else"[..]);
        io::copy(&mut i, &mut io::sink()).unwrap();
        assert!(i.table().is_none());
    }
}

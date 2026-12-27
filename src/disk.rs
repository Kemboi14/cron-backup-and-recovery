//! Disks inside a backup, read at any place without restoring them first: raw images,
//! VMware (stream-optimized VMDK) and Hyper-V (VHDX) disks.

use crate::model::Node;
use crate::repo::Repo;
use anyhow::{bail, Context, Result};
use futures::StreamExt;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::{Arc, Mutex};

/// Memory for downloaded data and for unpacked pieces of a disk, each.
const CACHE_BYTES: usize = 64 << 20;
/// Chunks downloaded at once when a disk is read in order.
const AHEAD: usize = 4;

/// Something with random access. Reading blocks: not for async code.
pub trait Disk: Send + Sync {
    fn size(&self) -> u64;
    /// Fills all of `out`, or fails.
    fn read_at(&self, at: u64, out: &mut [u8]) -> io::Result<()>;
}

pub type Shared = Arc<dyn Disk>;

fn bad(text: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text.into())
}

fn check_range(disk: &dyn Disk, at: u64, len: usize) -> io::Result<()> {
    match at.checked_add(len as u64) {
        Some(end) if end <= disk.size() => Ok(()),
        _ => Err(bad("read behind the end of the disk")),
    }
}

/// Keeps what was used last, up to `CACHE_BYTES`.
#[derive(Default)]
struct Cache {
    data: HashMap<u64, Arc<Vec<u8>>>,
    order: VecDeque<u64>,
    bytes: usize,
}

impl Cache {
    fn get(&mut self, key: u64) -> Option<Arc<Vec<u8>>> {
        let found = self.data.get(&key)?.clone();
        if self.order.back() != Some(&key) {
            self.order.retain(|k| *k != key);
            self.order.push_back(key);
        }
        Some(found)
    }

    fn put(&mut self, key: u64, value: Arc<Vec<u8>>) {
        self.bytes += value.len();
        if let Some(old) = self.data.insert(key, value) {
            self.bytes -= old.len();
            self.order.retain(|k| *k != key);
        }
        self.order.push_back(key);
        while self.bytes > CACHE_BYTES && self.order.len() > 1 {
            if let Some(old) = self.order.pop_front().and_then(|k| self.data.remove(&k)) {
                self.bytes -= old.len();
            }
        }
    }
}

// ---- a file in the repository --------------------------------------------

struct Stored {
    repo: Arc<Repo>,
    ids: Vec<String>,
    /// Where each chunk ends in the file.
    ends: Vec<u64>,
    cache: Mutex<Cache>,
    handle: tokio::runtime::Handle,
}

/// Open a file of a snapshot for reading at any place.
pub async fn open_file(repo: Arc<Repo>, node: &Node) -> Result<Shared> {
    let sizes: Vec<u64> = if node.chunk_sizes.len() == node.chunks.len() {
        node.chunk_sizes.iter().map(|s| u64::from(*s)).collect()
    } else {
        // Backups made before 0.10 do not say how long the chunks are.
        tracing::info!("{}: this backup is from an older version, so all of it is read once to open it", node.path);
        let mut all = futures::stream::iter(node.chunks.clone()).map(|id| { let repo = repo.clone(); async move { repo.get_chunk(&id).await.map(|c| c.len() as u64) } }).buffered(8);
        let mut sizes = Vec::with_capacity(node.chunks.len());
        while let Some(size) = all.next().await {
            sizes.push(size?);
        }
        sizes
    };
    let mut end = 0;
    let ends: Vec<u64> = sizes.iter().map(|s| { end += s; end }).collect();
    if end != node.size {
        bail!("{}: the snapshot does not agree about its size", node.path);
    }
    Ok(Arc::new(Stored { repo, ids: node.chunks.clone(), ends, cache: Mutex::default(), handle: tokio::runtime::Handle::current() }))
}

impl Stored {
    fn chunk(&self, i: usize) -> io::Result<Arc<Vec<u8>>> {
        let wanted: Vec<usize> = {
            let mut cache = self.cache.lock().unwrap();
            if let Some(c) = cache.get(i as u64) {
                return Ok(c);
            }
            let in_order = i > 0 && cache.data.contains_key(&(i as u64 - 1));
            let to = if in_order { (i + AHEAD).min(self.ids.len()) } else { i + 1 };
            (i..to).filter(|n| !cache.data.contains_key(&(*n as u64))).collect()
        };
        let got = self.handle.block_on(futures::future::join_all(wanted.iter().map(|n| self.repo.get_chunk(&self.ids[*n]))));
        let mut first = None;
        let mut cache = self.cache.lock().unwrap();
        // The wanted one is put last, so that it is not the first to go.
        for (n, data) in wanted.into_iter().zip(got).rev() {
            match data {
                Ok(d) => {
                    let start = n.checked_sub(1).map_or(0, |p| self.ends[p]);
                    if d.len() as u64 != self.ends[n] - start {
                        return Err(bad("a chunk has another size than the snapshot says"));
                    }
                    let d = Arc::new(d);
                    cache.put(n as u64, d.clone());
                    first = Some(d);
                }
                Err(e) if n == i => return Err(io::Error::other(format!("{e:#}"))),
                Err(_) => {} // tried again when it is needed
            }
        }
        first.ok_or_else(|| bad("chunk not found"))
    }
}

impl Disk for Stored {
    fn size(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0)
    }

    fn read_at(&self, mut at: u64, mut out: &mut [u8]) -> io::Result<()> {
        check_range(self, at, out.len())?;
        while !out.is_empty() {
            let i = self.ends.partition_point(|end| *end <= at);
            let start = i.checked_sub(1).map_or(0, |p| self.ends[p]);
            let data = self.chunk(i)?;
            let from = (at - start) as usize;
            let n = out.len().min(data.len() - from);
            out[..n].copy_from_slice(&data[from..from + n]);
            out = &mut out[n..];
            at += n as u64;
        }
        Ok(())
    }
}

// ---- part of a disk, and disks as streams --------------------------------

/// Pieces of other disks, one after the other. One piece is a partition.
pub struct Pieces {
    /// End in this disk, source, start in the source
    pieces: Vec<(u64, Shared, u64)>,
}

impl Pieces {
    pub fn new(parts: Vec<(Shared, Range<u64>)>) -> Result<Pieces> {
        let mut end = 0u64;
        let mut pieces = Vec::new();
        for (disk, range) in parts {
            if range.start > range.end || range.end > disk.size() {
                bail!("a volume reaches behind the end of its disk");
            }
            end = end.checked_add(range.end - range.start).context("impossible size")?;
            pieces.push((end, disk, range.start));
        }
        Ok(Pieces { pieces })
    }
}

impl Disk for Pieces {
    fn size(&self) -> u64 {
        self.pieces.last().map_or(0, |p| p.0)
    }

    fn read_at(&self, mut at: u64, mut out: &mut [u8]) -> io::Result<()> {
        check_range(self, at, out.len())?;
        while !out.is_empty() {
            let i = self.pieces.partition_point(|p| p.0 <= at);
            let begin = i.checked_sub(1).map_or(0, |p| self.pieces[p].0);
            let (end, disk, start) = &self.pieces[i];
            let n = (out.len() as u64).min(end - at) as usize;
            disk.read_at(start + (at - begin), &mut out[..n])?;
            out = &mut out[n..];
            at += n as u64;
        }
        Ok(())
    }
}

/// A disk as `Read + Seek`.
pub struct Cursor {
    pub disk: Shared,
    pub at: u64,
}

impl Cursor {
    pub fn new(disk: Shared) -> Cursor {
        Cursor { disk, at: 0 }
    }
}

impl Read for Cursor {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = (out.len() as u64).min(self.disk.size().saturating_sub(self.at)) as usize;
        self.disk.read_at(self.at, &mut out[..n])?;
        self.at += n as u64;
        Ok(n)
    }
}

impl io::Write for Cursor {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "a backup is never changed"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Cursor {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.disk.size().checked_add_signed(n),
            SeekFrom::Current(n) => self.at.checked_add_signed(n),
        };
        self.at = at.ok_or_else(|| bad("impossible position"))?;
        Ok(self.at)
    }
}

// ---- disk formats --------------------------------------------------------

pub(crate) fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

pub(crate) fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

pub(crate) fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Read `len` bytes; damaged tables must not make us ask for absurd amounts of memory.
pub(crate) fn take(disk: &dyn Disk, at: u64, len: usize) -> io::Result<Vec<u8>> {
    if len > 256 << 20 {
        return Err(bad("impossible table size"));
    }
    check_range(disk, at, len)?;
    let mut out = vec![0; len];
    disk.read_at(at, &mut out)?;
    Ok(out)
}

/// The disk that an image file describes.
pub fn open_image(file: Shared) -> Result<Shared> {
    let head = take(&*file, 0, 512.min(file.size() as usize))?;
    if head.starts_with(b"KDMV") && head.len() == 512 {
        return Ok(Arc::new(Vmdk::open(file, head)?));
    }
    if head.starts_with(b"vhdxfile") {
        return Ok(Arc::new(Vhdx::open(file)?));
    }
    if head.starts_with(b"# Disk Descriptor") || head.starts_with(b"QFI\xfb") || head.starts_with(b"conectix") || head.starts_with(b"VMA\0") {
        bail!("this kind of disk file cannot be opened inside a backup; restore it instead");
    }
    Ok(file)
}

struct Vmdk {
    file: Shared,
    size: u64,
    grain: u64,
    /// Entries in a grain table
    per_table: u64,
    compressed: bool,
    directory: Vec<u32>,
    tables: Mutex<HashMap<u32, Arc<Vec<u32>>>>,
    cache: Mutex<Cache>,
}

fn numbers(raw: &[u8]) -> Vec<u32> {
    raw.as_chunks::<4>().0.iter().map(|c| u32_at(c, 0)).collect()
}

impl Vmdk {
    fn open(file: Shared, mut head: Vec<u8>) -> Result<Vmdk> {
        if u64_at(&head, 56) == u64::MAX {
            // Written in one go: the real header is near the end.
            head = take(&*file, file.size().saturating_sub(1024), 512)?;
            if !head.starts_with(b"KDMV") {
                bail!("the VMDK has no end; it is damaged or incomplete");
            }
        }
        let (sectors, grain, per_table) = (u64_at(&head, 12), u64_at(&head, 20), u64::from(u32_at(&head, 44)));
        if !(8..=65536).contains(&grain) || !(1..=65536).contains(&per_table) || sectors > 1 << 45 {
            bail!("the VMDK header is damaged");
        }
        let count = sectors.div_ceil(grain * per_table);
        let start = u64_at(&head, 56).checked_mul(512).context("the VMDK header is damaged")?;
        let directory = numbers(&take(&*file, start, usize::try_from(count * 4)?)?);
        Ok(Vmdk {
            file, size: sectors * 512, grain: grain * 512, per_table,
            compressed: u32_at(&head, 8) & (1 << 16) != 0,
            directory, tables: Mutex::default(), cache: Mutex::default(),
        })
    }

    /// Sector of a grain in the file; 0 and 1 mean that it is empty.
    fn place(&self, n: u64) -> io::Result<u32> {
        let table = self.directory[(n / self.per_table) as usize];
        if table == 0 {
            return Ok(0);
        }
        let known = self.tables.lock().unwrap().get(&table).cloned();
        let entries = match known {
            Some(t) => t,
            None => {
                let t = Arc::new(numbers(&take(&*self.file, u64::from(table) * 512, self.per_table as usize * 4)?));
                self.tables.lock().unwrap().insert(table, t.clone());
                t
            }
        };
        Ok(entries[(n % self.per_table) as usize])
    }

    fn grain(&self, n: u64) -> io::Result<Option<Arc<Vec<u8>>>> {
        if let Some(g) = self.cache.lock().unwrap().get(n) {
            return Ok(Some(g));
        }
        let place = u64::from(self.place(n)?) * 512;
        if place <= 512 {
            return Ok(None);
        }
        let grain = self.grain as usize;
        let data = if self.compressed {
            let marker = take(&*self.file, place, 12)?;
            let packed = u32_at(&marker, 8) as usize;
            if u64_at(&marker, 0) != n * self.grain / 512 || packed > 2 * grain + 1024 {
                return Err(bad("the VMDK is damaged"));
            }
            let raw = take(&*self.file, place + 12, packed)?;
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&raw, grain).map_err(|e| bad(format!("the VMDK is damaged: {e}")))?
        } else {
            take(&*self.file, place, grain)?
        };
        // The last one of a disk may be shorter.
        let expected = (self.size - n * self.grain).min(self.grain) as usize;
        if data.len() < expected {
            return Err(bad("the VMDK is damaged: a piece is too short"));
        }
        let data = Arc::new(data);
        self.cache.lock().unwrap().put(n, data.clone());
        Ok(Some(data))
    }
}

impl Disk for Vmdk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, mut at: u64, mut out: &mut [u8]) -> io::Result<()> {
        check_range(self, at, out.len())?;
        while !out.is_empty() {
            let from = (at % self.grain) as usize;
            let n = out.len().min(self.grain as usize - from);
            match self.grain(at / self.grain)? {
                Some(data) => out[..n].copy_from_slice(&data[from..from + n]),
                None => out[..n].fill(0),
            }
            out = &mut out[n..];
            at += n as u64;
        }
        Ok(())
    }
}

struct Vhdx {
    file: Shared,
    size: u64,
    block: u64,
    /// Data blocks between two bitmap entries in `table`
    ratio: u64,
    table: Vec<u64>,
}

/// A GUID as it is stored.
fn guid(text: &str) -> [u8; 16] {
    let b = hex::decode(text.replace('-', "")).expect("a GUID");
    [b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]
}

impl Vhdx {
    fn open(file: Shared) -> Result<Vhdx> {
        // Two headers; the one with the higher number counts.
        let heads = [take(&*file, 64 << 10, 4096)?, take(&*file, 128 << 10, 4096)?];
        let head = heads.iter().filter(|h| h.starts_with(b"head")).max_by_key(|h| u64_at(h, 8)).context("the VHDX has no header")?;
        if head[48..64] != [0; 16] {
            bail!("the VHDX was not closed cleanly; restore it and open it with Hyper-V");
        }
        let regions = take(&*file, 192 << 10, 64 << 10)?;
        if !regions.starts_with(b"regi") {
            bail!("the VHDX has no region table");
        }
        let entry = |table: &[u8], from: usize, count: usize, id: &str| {
            let id = guid(id);
            (0..count).map(|i| from + i * 32).find(|at| table.get(*at..at + 32).is_some_and(|e| e[..16] == id))
        };
        let region = |id| {
            let at = entry(&regions, 16, (u32_at(&regions, 8) as usize).min(2047), id).context("the VHDX is damaged")?;
            Ok::<_, anyhow::Error>((u64_at(&regions, at + 16), u32_at(&regions, at + 24) as usize))
        };
        let (table_at, table_len) = region("2DC27766-F623-4200-9D64-115E9BFD4A08")?;
        let (meta_at, meta_len) = region("8B7CA206-4790-4B9A-B8FE-575F050F886E")?;
        let meta = take(&*file, meta_at, meta_len.max(64 << 10))?;
        let item = |id, len: usize| {
            let at = entry(&meta, 32, (u16_at(&meta, 10) as usize).min(2047), id).context("the VHDX is damaged")?;
            let from = u32_at(&meta, at + 16) as usize;
            meta.get(from..from + len).context("the VHDX is damaged")
        };
        let settings = item("CAA16737-FA36-4D43-B3B6-33F0AA44E76B", 8)?;
        let block = u64::from(u32_at(settings, 0));
        if u32_at(settings, 4) & 2 != 0 {
            bail!("this VHDX only holds changes to another disk; restore the machine to use it");
        }
        let size = u64_at(item("2FA54224-CD1B-4876-B211-5DBED83BF4B8", 8)?, 0);
        let sector = u64::from(u32_at(item("8141BF1D-A96F-4709-BA47-F233A8FAAB5F", 4)?, 0));
        if !block.is_power_of_two() || !(1 << 20..=256 << 20).contains(&block) || !matches!(sector, 512 | 4096) || size > 1 << 50 {
            bail!("the VHDX is damaged");
        }
        let table = take(&*file, table_at, table_len)?.as_chunks::<8>().0.iter().map(|c| u64_at(c, 0)).collect();
        Ok(Vhdx { file, size, block, ratio: (sector << 23) / block, table })
    }
}

impl Disk for Vhdx {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, mut at: u64, mut out: &mut [u8]) -> io::Result<()> {
        check_range(self, at, out.len())?;
        while !out.is_empty() {
            let (n, from) = (at / self.block, at % self.block);
            let len = (out.len() as u64).min(self.block - from) as usize;
            let entry = *self.table.get((n + n / self.ratio) as usize).ok_or_else(|| bad("the VHDX is damaged"))?;
            match entry & 7 {
                6 => self.file.read_at((entry & !0xf_ffff) + from, &mut out[..len])?,
                7 => return Err(bad("this VHDX only holds changes to another disk")),
                _ => out[..len].fill(0),
            }
            out = &mut out[len..];
            at += len as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub struct Memory(pub Vec<u8>);

    impl Disk for Memory {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&self, at: u64, out: &mut [u8]) -> io::Result<()> {
            check_range(self, at, out.len())?;
            out.copy_from_slice(&self.0[at as usize..at as usize + out.len()]);
            Ok(())
        }
    }

    #[test]
    fn joins_pieces() {
        let a: Shared = Arc::new(Memory((0..100).collect()));
        let p = Pieces::new(vec![(a.clone(), 10..20), (a.clone(), 50..53), (a.clone(), 0..5)]).unwrap();
        let mut out = [0; 10];
        p.read_at(7, &mut out).unwrap();
        assert_eq!(out, [17, 18, 19, 50, 51, 52, 0, 1, 2, 3]);
        assert!(p.read_at(9, &mut out).is_err());
        assert!(Pieces::new(vec![(a, 90..101)]).is_err());
    }

    #[test]
    fn damaged_images_are_errors() {
        for magic in [&b"KDMV"[..], b"vhdxfile"] {
            for fill in [0u8, 1, 0x7f, 0xff] {
                let mut raw = vec![fill; 300 << 10];
                raw[..magic.len()].copy_from_slice(magic);
                raw[64 << 10..][..4].copy_from_slice(b"head");
                raw[192 << 10..][..4].copy_from_slice(b"regi");
                if let Ok(d) = open_image(Arc::new(Memory(raw))) {
                    let _ = take(&*d, 0, 512.min(d.size() as usize));
                }
            }
        }
    }

    #[test]
    fn the_cache_stays_small() {
        let mut c = Cache::default();
        for i in 0..200 {
            c.put(i, Arc::new(vec![0; 1 << 20]));
            c.get(3);
        }
        assert!(c.bytes <= CACHE_BYTES && c.get(3).is_some() && c.get(5).is_none());
        assert_eq!(c.data.len(), c.order.len());
    }
}

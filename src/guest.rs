//! Files inside the disks of a virtual machine in a backup, without restoring the machine.
//! Reads MBR and GPT partitions, LVM, and the file systems ext2/3/4, NTFS and FAT.

use crate::disk::{self, take, u16_at, u32_at, u64_at, Cursor, Pieces, Shared};
use crate::model::{NodeKind, Tree};
use crate::repo::Repo;
use anyhow::{anyhow, bail, Context, Result};
use ntfs::attribute_value::NtfsAttributeValue;
use ntfs::structured_values::{NtfsFileAttributeFlags, NtfsFileNamespace};
use ntfs::{NtfsAttributeFlags, NtfsAttributeType, NtfsReadSeek};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

/// A machine or disk image in a snapshot.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Saved {
    /// Folder or file in the snapshot, which also identifies it.
    pub path: String,
    pub name: String,
    /// "vsphere", "hyperv", "proxmox", "machines" (KVM) or "disks"
    pub kind: String,
    pub complete: bool,
    /// Whether its files can be opened here.
    pub readable: bool,
    /// Whether cbr can create the machine again.
    pub restorable: bool,
}

pub(crate) fn is_image(path: &str) -> bool {
    let p = path.to_lowercase();
    [".vmdk", ".vhdx", ".img", ".vma"].iter().any(|e| p.ends_with(e))
}

/// All machines and disk images in a snapshot.
pub fn saved(tree: &Tree) -> Vec<Saved> {
    let mut out: BTreeMap<String, Saved> = BTreeMap::new();
    for n in tree.nodes.iter().filter(|n| n.kind == NodeKind::File) {
        let parts: Vec<&str> = n.path.split('/').collect();
        let depth = match parts[0] {
            "vsphere" => 3,
            "hyperv" | "proxmox" | "machines" => 2,
            "disks" if parts.len() == 2 && is_image(&n.path) => 2,
            _ => continue,
        };
        if parts.len() < depth || (parts.len() == depth && parts[0] != "disks") {
            continue;
        }
        let path = parts[..depth].join("/");
        let s = out.entry(path.clone()).or_insert_with(|| Saved {
            path, name: parts[depth - 1].into(), kind: parts[0].into(), complete: true, readable: false, restorable: false,
        });
        s.readable |= is_image(&n.path);
        s.complete &= parts.last() != Some(&"INCOMPLETE.txt");
        let last = parts.last().unwrap_or(&"");
        s.restorable |= match parts[0] {
            "vsphere" => *last == "machine.ovf",
            "hyperv" => last.to_lowercase().ends_with(".vmcx"),
            "proxmox" => last.ends_with(".vma") || last.ends_with(".tar"),
            _ => false,
        };
    }
    out.into_values().collect()
}

/// The machine that a person means.
pub fn find<'a>(all: &'a [Saved], name: &str) -> Result<&'a Saved> {
    match all.iter().filter(|s| s.path == name || s.name == name).collect::<Vec<_>>().as_slice() {
        [one] => Ok(one),
        [] => bail!("this snapshot has no machine or disk '{name}'. There are: {}", all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")),
        many => bail!("several have this name. Name one: {}", many.iter().map(|s| s.path.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

/// Open the disks of a machine, in the order of their names.
pub async fn open_disks(repo: &Arc<Repo>, tree: &Tree, machine: &Saved) -> Result<Vec<(String, Shared)>> {
    if !machine.complete {
        bail!("the backup of {} is not complete; use an older one", machine.name);
    }
    let below = format!("{}/", machine.path);
    let mut out = Vec::new();
    for n in tree.nodes.iter().filter(|n| n.kind == NodeKind::File && is_image(&n.path) && (n.path == machine.path || n.path.starts_with(&below))) {
        let file = disk::open_file(repo.clone(), n).await?;
        if n.path.ends_with(".vma") {
            let table = match tree.nodes.iter().find(|t| t.path == format!("{}.table", n.path)) {
                Some(t) => Some(disk::open_file(repo.clone(), t).await?),
                None => None,
            };
            out.extend(tokio::task::spawn_blocking(move || crate::vma::open(file, table)).await?.with_context(|| n.path.clone())?);
            continue;
        }
        let disk = tokio::task::spawn_blocking(move || disk::open_image(file)).await?.with_context(|| n.path.clone())?;
        out.push((n.path.rsplit('/').next().unwrap_or_default().to_string(), disk));
    }
    if out.is_empty() {
        bail!("cbr cannot open the disks of {}; restore the machine instead", machine.name);
    }
    Ok(out)
}

// ---- volumes -------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Ext,
    Ntfs,
    Fat,
    Xfs,
}

#[derive(Clone)]
pub struct Volume {
    /// Unique name without '/', e.g. "disk0-part2" or "vg-root"
    pub name: String,
    pub size: u64,
    /// What it holds, for people.
    pub about: String,
    format: Option<Format>,
    disk: Shared,
}

impl Volume {
    pub fn readable(&self) -> bool {
        self.format.is_some()
    }
}

fn partitions(disk: &Shared) -> Vec<(u32, u64, u64)> {
    let Ok(first) = take(&**disk, 0, 512) else { return Vec::new() };
    for sector in [512u64, 4096] {
        let Ok(head) = take(&**disk, sector, 512) else { continue };
        if !head.starts_with(b"EFI PART") {
            continue;
        }
        let (at, count, len) = (u64_at(&head, 72), u32_at(&head, 80).min(1024) as usize, u32_at(&head, 84) as usize);
        if !(128..=4096).contains(&len) {
            return Vec::new();
        }
        let Some(Ok(table)) = at.checked_mul(sector).map(|at| take(&**disk, at, count * len)) else { return Vec::new() };
        let entries = table.chunks_exact(len).enumerate().filter(|(_, e)| e[..16] != [0; 16]);
        return entries
            .filter_map(|(i, e)| {
                let (from, to) = (u64_at(e, 32).checked_mul(sector)?, u64_at(e, 40).checked_add(1)?.checked_mul(sector)?);
                (from < to).then_some((i as u32 + 1, from, to))
            })
            .collect();
    }
    if u16_at(&first, 510) != 0xaa55 || first[446..510].chunks(16).any(|e| e[0] & 0x7f != 0) {
        return Vec::new();
    }
    let entries = |table: &[u8]| -> Vec<(u8, u64, u64)> {
        table[446..510].chunks(16).map(|e| (e[4], u64::from(u32_at(e, 8)), u64::from(u32_at(e, 12)))).collect()
    };
    let mut out = Vec::new();
    for (i, (kind, from, count)) in entries(&first).into_iter().enumerate() {
        match kind {
            0 => {}
            // Logical partitions are a chain of tables, each relative to the first one.
            5 | 0xf | 0x85 => {
                let mut next = from;
                for number in 5..128 {
                    let Ok(table) = take(&**disk, next * 512, 512) else { break };
                    let list = entries(&table);
                    if u16_at(&table, 510) != 0xaa55 || list[0].0 == 0 {
                        break;
                    }
                    out.push((number, (next + list[0].1) * 512, (next + list[0].1 + list[0].2) * 512));
                    if list[1].0 == 0 {
                        break;
                    }
                    next = from + list[1].1;
                }
            }
            _ => out.push((i as u32 + 1, from * 512, (from + count) * 512)),
        }
    }
    out
}

/// What a volume holds. `None`: nothing that is known.
fn identify(disk: &Shared) -> Option<(Option<Format>, &'static str)> {
    let start = take(&**disk, 0, (68 << 10).min(disk.size() as usize)).ok()?;
    let has = |at: usize, magic: &[u8]| start.get(at..at + magic.len()) == Some(magic);
    Some(if has(1080, &[0x53, 0xef]) {
        (Some(Format::Ext), "Linux (ext)")
    } else if has(3, b"NTFS    ") {
        (Some(Format::Ntfs), "Windows (NTFS)")
    } else if has(3, b"-FVE-FS-") {
        (None, "encrypted with BitLocker")
    } else if has(54, b"FAT") || has(82, b"FAT32") {
        (Some(Format::Fat), "FAT")
    } else if has(0, b"XFSB") {
        (Some(Format::Xfs), "Linux (XFS)")
    } else if has(0x10040, b"_BHRfS_M") {
        (None, "Linux (Btrfs), not supported yet")
    } else if has(0, b"LUKS\xba\xbe") {
        (None, "encrypted with LUKS")
    } else {
        return None;
    })
}

/// The volumes on the disks of one machine. LVM volumes can reach over several disks.
pub fn volumes(disks: &[(String, Shared)]) -> Result<Vec<Volume>> {
    let mut found: Vec<(String, Shared)> = Vec::new();
    for (i, (_, disk)) in disks.iter().enumerate() {
        let parts = partitions(disk);
        if parts.is_empty() {
            found.push((format!("disk{i}"), disk.clone()));
        }
        for (n, from, to) in parts {
            // A table can be wrong; the rest of the disk may still be fine.
            if let Ok(p) = Pieces::new(vec![(disk.clone(), from..to.min(disk.size()))]) {
                found.push((format!("disk{i}-part{n}"), Arc::new(p)));
            }
        }
    }
    let lvm = lvm::volumes(&found.iter().map(|(_, d)| d.clone()).collect::<Vec<_>>());
    found.extend(lvm);
    let mut out: Vec<Volume> = Vec::new();
    for (name, disk) in found {
        if let Some((format, about)) = identify(&disk) {
            let mut name = name.replace(['/', '\\'], "_");
            while out.iter().any(|v| v.name == name) {
                name += "_";
            }
            out.push(Volume { name, size: disk.size(), about: about.into(), format, disk });
        }
    }
    Ok(out)
}

mod lvm {
    use super::*;

    #[derive(Debug)]
    enum Value {
        Section(Vec<(String, Value)>),
        Text(String),
        Number(u64),
        List(Vec<Value>),
    }

    impl Value {
        fn get(&self, key: &str) -> Option<&Value> {
            match self {
                Value::Section(s) => s.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }
        fn section(&self, key: &str) -> &[(String, Value)] {
            match self.get(key) {
                Some(Value::Section(s)) => s,
                _ => &[],
            }
        }
        fn number(&self, key: &str) -> Option<u64> {
            match self.get(key) {
                Some(Value::Number(n)) => Some(*n),
                _ => None,
            }
        }
        fn text(&self, key: &str) -> Option<&str> {
            match self.get(key) {
                Some(Value::Text(t)) => Some(t),
                _ => None,
            }
        }
    }

    /// Words, quoted texts and single signs of the LVM description.
    fn words(text: &str) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        let mut c = text.chars().peekable();
        while let Some(x) = c.next() {
            match x {
                '#' => while c.next_if(|x| *x != '\n').is_some() {},
                '"' => {
                    let mut t = String::new();
                    while let Some(x) = c.next() {
                        match x {
                            '"' => break,
                            '\\' => t.extend(c.next()),
                            x => t.push(x),
                        }
                    }
                    out.push((true, t));
                }
                '{' | '}' | '[' | ']' | '=' | ',' => out.push((false, x.into())),
                x if x.is_whitespace() || x == '\0' => {}
                x => {
                    let mut t = String::from(x);
                    while let Some(x) = c.next_if(|x| !x.is_whitespace() && !"{}[]=,\"#\0".contains(*x)) {
                        t.push(x);
                    }
                    out.push((false, t));
                }
            }
        }
        out
    }

    type Words = std::iter::Peekable<std::vec::IntoIter<(bool, String)>>;

    fn value(w: &mut Words) -> Option<Value> {
        let (quoted, t) = w.next()?;
        if quoted {
            return Some(Value::Text(t));
        }
        if t == "[" {
            let mut list = Vec::new();
            loop {
                if w.next_if(|(q, t)| !q && t == "]").is_some() {
                    return Some(Value::List(list));
                }
                list.push(value(w)?);
                w.next_if(|(q, t)| !q && t == ",");
            }
        }
        Some(t.parse().map_or(Value::Text(t), Value::Number))
    }

    fn section(w: &mut Words, depth: usize) -> Option<Value> {
        let mut out = Vec::new();
        while let Some((_, key)) = w.next() {
            if key == "}" {
                break;
            }
            let v = match w.next()?.1.as_str() {
                "{" if depth < 16 => section(w, depth + 1)?,
                "=" => value(w)?,
                _ => return None,
            };
            out.push((key, v));
        }
        Some(Value::Section(out))
    }

    /// Id and description of the volume group, if this is one of its disks.
    fn label(disk: &Shared) -> Option<(String, String)> {
        let start = take(&**disk, 0, 4096).ok()?;
        let sector = start.chunks(512).find(|s| s.starts_with(b"LABELONE") && s[24..32] == *b"LVM2 001")?;
        let head = sector.get(u32_at(sector, 20) as usize..)?;
        let id = std::str::from_utf8(head.get(..32)?).ok()?.to_string();
        // Data areas, a zero entry, then areas with the description.
        let areas: Vec<(u64, u64)> = head.get(40..)?.as_chunks::<16>().0.iter().map(|c| (u64_at(c, 0), u64_at(c, 8))).collect();
        let data = areas.iter().position(|a| a.0 == 0)?;
        for (at, _) in areas[data + 1..].iter().take_while(|a| a.0 != 0) {
            let Ok(h) = take(&**disk, *at, 512) else { continue };
            if h[4..20] != *b" LVM2 x[5A%r0N*>" {
                continue;
            }
            let (area, from, len) = (u64_at(&h, 32), u64_at(&h, 40), u64_at(&h, 48));
            if from == 0 || len == 0 || from >= area || len > area {
                continue;
            }
            // The area is a ring; its first sector is the header.
            let first = len.min(area - from);
            let Ok(mut text) = take(&**disk, at.checked_add(from)?, first as usize) else { continue };
            if first < len {
                text.extend(take(&**disk, at + 512, (len - first) as usize).ok()?);
            }
            return Some((id, String::from_utf8_lossy(&text).into_owned()));
        }
        Some((id, String::new()))
    }

    pub fn volumes(disks: &[Shared]) -> Vec<(String, Shared)> {
        let labels: Vec<(String, String, Shared)> = disks.iter().filter_map(|d| label(d).map(|(id, text)| (id, text, d.clone()))).collect();
        let mut groups: BTreeMap<String, Value> = BTreeMap::new();
        for (_, text, _) in &labels {
            let Some(Value::Section(all)) = section(&mut words(text).into_iter().peekable(), 0) else { continue };
            for (name, v) in all {
                // All disks of a group describe it; the newest description counts.
                if matches!(v, Value::Section(_)) && groups.get(&name).is_none_or(|old| old.number("seqno") < v.number("seqno")) {
                    groups.insert(name, v);
                }
            }
        }
        let mut out = Vec::new();
        for (group, g) in &groups {
            for (name, lv) in g.section("logical_volumes") {
                if let Some(disk) = volume(g, lv, &labels) {
                    out.push((format!("{group}-{name}"), disk));
                }
            }
        }
        out
    }

    fn volume(group: &Value, lv: &Value, labels: &[(String, String, Shared)]) -> Option<Shared> {
        let extent = group.number("extent_size")?.checked_mul(512)?;
        let mut segments: Vec<&Value> = match lv {
            Value::Section(s) => s.iter().filter(|(k, _)| k.starts_with("segment") && k != "segment_count").map(|(_, v)| v).collect(),
            _ => return None,
        };
        segments.sort_by_key(|s| s.number("start_extent"));
        let mut parts = Vec::new();
        for s in segments {
            // Mirrors, thin volumes and real stripes are left out.
            if s.text("type")? != "striped" || s.number("stripe_count")? != 1 {
                return None;
            }
            let Some(Value::List(l)) = s.get("stripes") else { return None };
            let [Value::Text(pv), Value::Number(first)] = l.as_slice() else { return None };
            let (_, pv) = group.section("physical_volumes").iter().find(|(k, _)| k == pv)?;
            let id = pv.text("id")?.replace('-', "");
            let disk = labels.iter().find(|(i, ..)| *i == id)?.2.clone();
            let from = pv.number("pe_start")?.checked_mul(512)?.checked_add(first.checked_mul(extent)?)?;
            let to = from.checked_add(s.number("extent_count")?.checked_mul(extent)?)?;
            parts.push((disk, from..to));
        }
        if parts.is_empty() {
            return None;
        }
        Some(Arc::new(Pieces::new(parts).ok()?))
    }
}

// ---- files ---------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: NodeKind,
    pub size: u64,
    pub mtime: Option<i64>,
}

struct Ext(Shared);

impl ext4_view::Ext4Read for Ext {
    fn read(&mut self, at: u64, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> {
        Ok(self.0.read_at(at, out)?)
    }
}

/// A file system. Not for sharing between threads; opening one is cheap.
enum Fs {
    Ext(ext4_view::Ext4),
    Ntfs(Box<ntfs::Ntfs>, Cursor),
    Fat(Box<fatfs::FileSystem<Cursor>>),
    Xfs(crate::xfs::Xfs),
}

fn parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|p| !p.is_empty())
}

fn ntfs_time(t: ntfs::NtfsTime) -> i64 {
    (t.nt_timestamp() / 10_000_000) as i64 - 11_644_473_600
}

impl Fs {
    fn open(v: &Volume) -> Result<Fs> {
        let mut cursor = Cursor { disk: v.disk.clone(), at: 0 };
        Ok(match v.format.with_context(|| format!("{} cannot be opened: {}", v.name, v.about))? {
            Format::Ext => Fs::Ext(ext4_view::Ext4::load(Box::new(Ext(v.disk.clone()))).map_err(|e| anyhow!("{e}"))?),
            Format::Ntfs => {
                let mut n = ntfs::Ntfs::new(&mut cursor)?;
                n.read_upcase_table(&mut cursor)?;
                Fs::Ntfs(Box::new(n), cursor)
            }
            Format::Xfs => Fs::Xfs(crate::xfs::Xfs::open(v.disk.clone())?),
            Format::Fat => Fs::Fat(Box::new(fatfs::FileSystem::new(cursor, fatfs::FsOptions::new().update_accessed_date(false))?)),
        })
    }

    fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        match self {
            Fs::Ext(fs) => {
                for e in fs.read_dir(format!("/{path}").as_str()).map_err(|e| anyhow!("{e}"))? {
                    let e = e.map_err(|e| anyhow!("{e}"))?;
                    let name = e.file_name().display().to_string();
                    if name == "." || name == ".." {
                        continue;
                    }
                    let m = e.metadata().map_err(|e| anyhow!("{e}"))?;
                    let kind = if m.is_dir() {
                        NodeKind::Dir
                    } else if m.is_symlink() {
                        NodeKind::Symlink
                    } else if m.file_type().is_regular_file() {
                        NodeKind::File
                    } else {
                        continue; // devices, sockets
                    };
                    out.push(Entry { name, kind, size: m.len(), mtime: Some(m.modified().seconds()) });
                }
            }
            Fs::Ntfs(n, c) => {
                let dir = ntfs_file(n, c, path)?;
                let index = dir.directory_index(c)?;
                let mut entries = index.entries();
                while let Some(e) = entries.next(c) {
                    let e = e?;
                    let Some(key) = e.key() else { continue };
                    let key = key?;
                    // Short names (PROGRA~1) are second names of the same file; $MFT and such are
                    // not files.
                    if key.namespace() == NtfsFileNamespace::Dos || e.file_reference().file_record_number() < 16 {
                        continue;
                    }
                    let link = key.file_attributes().contains(NtfsFileAttributeFlags::REPARSE_POINT) && key.is_directory();
                    let kind = if link { NodeKind::Symlink } else if key.is_directory() { NodeKind::Dir } else { NodeKind::File };
                    out.push(Entry { name: key.name().to_string_lossy(), kind, size: key.data_size(), mtime: Some(ntfs_time(key.modification_time())) });
                }
            }
            Fs::Xfs(fs) => {
                for (name, i) in fs.list(&fs.find(parts(path))?)? {
                    if let Some(kind) = i.kind() {
                        out.push(Entry { name, kind, size: i.size, mtime: Some(i.mtime) });
                    }
                }
            }
            Fs::Fat(fs) => {
                let mut dir = fs.root_dir();
                for p in parts(path) {
                    dir = dir.open_dir(p)?;
                }
                for e in dir.iter() {
                    let e = e?;
                    let name = e.file_name();
                    if name != "." && name != ".." {
                        let t = e.modified();
                        let day = chrono::NaiveDate::from_ymd_opt(t.date.year.into(), t.date.month.into(), t.date.day.into());
                        let t = day.and_then(|d| d.and_hms_opt(t.time.hour.into(), t.time.min.into(), t.time.sec.into()));
                        out.push(Entry { name, kind: if e.is_dir() { NodeKind::Dir } else { NodeKind::File }, size: e.len(), mtime: t.map(|t| t.and_utc().timestamp()) });
                    }
                }
            }
        }
        out.sort_by_cached_key(|e| (e.kind != NodeKind::Dir, e.name.to_lowercase()));
        Ok(out)
    }

    /// Write a file to `to`; returns its size.
    fn copy(&mut self, path: &str, to: &mut dyn Write) -> Result<u64> {
        match self {
            Fs::Ext(fs) => {
                let mut f = fs.open(format!("/{path}").as_str()).map_err(|e| anyhow!("{e}"))?;
                copy(&mut f, to)
            }
            Fs::Ntfs(n, c) => {
                let file = ntfs_file(n, c, path)?;
                let item = file.data(c, "").context("it is not a file")??;
                let attribute = item.to_attribute()?;
                // Reading these as they are would give wrong content without an error.
                if attribute.flags().contains(NtfsAttributeFlags::ENCRYPTED) {
                    bail!("Windows has encrypted this file");
                }
                let mut moved = attribute.flags().contains(NtfsAttributeFlags::COMPRESSED) || file.data(c, "WofCompressedData").is_some();
                let mut all = file.attributes();
                while let Some(a) = all.next(c) {
                    moved |= a?.to_attribute()?.ty()? == NtfsAttributeType::ReparsePoint;
                }
                if moved {
                    bail!("it is a link, or Windows has compressed or moved it; restore the machine to read it");
                }
                let value = attribute.value(c)?;
                let size = copy(&mut NtfsReader { value, cursor: c }, to)?;
                Ok(size)
            }
            Fs::Xfs(fs) => fs.copy(&fs.find(parts(path))?, to),
            Fs::Fat(fs) => copy(&mut fs.root_dir().open_file(path)?, to),
        }
    }
}

struct NtfsReader<'n, 'f> {
    value: NtfsAttributeValue<'n, 'f>,
    cursor: &'n mut Cursor,
}

impl Read for NtfsReader<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.value.read(self.cursor, out).map_err(io::Error::other)
    }
}

fn copy(from: &mut dyn Read, to: &mut dyn Write) -> Result<u64> {
    let mut buf = vec![0; 256 << 10];
    let mut size = 0;
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok(size);
        }
        to.write_all(&buf[..n])?;
        size += n as u64;
    }
}

fn ntfs_file<'n>(n: &'n ntfs::Ntfs, c: &mut Cursor, path: &str) -> Result<ntfs::NtfsFile<'n>> {
    let mut at = n.root_directory(c)?;
    for p in parts(path) {
        let index = at.directory_index(c)?;
        let mut finder = index.finder();
        let entry = ntfs::indexes::NtfsFileNameIndex::find(&mut finder, n, c, p).with_context(|| format!("there is no '{p}'"))??;
        let next = entry.to_file(n, c)?;
        at = next;
    }
    Ok(at)
}

/// Volume and the path in it, of a path like "disk0-part2/etc/hosts".
fn split<'a, 'p>(volumes: &'a [Volume], path: &'p str) -> Result<(&'a Volume, &'p str)> {
    let path = path.trim_matches('/');
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    let v = volumes.iter().find(|v| v.name == first);
    Ok((v.with_context(|| format!("there is no volume '{first}'. There are: {}", volumes.iter().map(|v| v.name.as_str()).collect::<Vec<_>>().join(", ")))?, rest))
}

/// A folder in the machine. Blocks, as do the others here.
pub fn list(volumes: &[Volume], path: &str) -> Result<Vec<Entry>> {
    let (v, path) = split(volumes, path)?;
    Fs::open(v)?.list(path).with_context(|| format!("reading /{path} in {}", v.name))
}

/// One file in the machine.
pub fn read(volumes: &[Volume], path: &str, to: &mut dyn Write) -> Result<u64> {
    let (v, path) = split(volumes, path)?;
    Fs::open(v)?.copy(path, to).with_context(|| format!("reading /{path} in {}", v.name))
}

/// What [`extract`] did.
#[derive(Debug, Default)]
pub struct Extracted {
    pub files: u64,
    pub bytes: u64,
    /// Things that were left out, with the reason.
    pub skipped: Vec<String>,
}

/// Copy a file or a folder with everything in it into the folder `target`.
pub fn extract(volumes: &[Volume], path: &str, target: &Path) -> Result<Extracted> {
    let (v, path) = split(volumes, path)?;
    let mut fs = Fs::open(v)?;
    let mut done = Extracted::default();
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    std::fs::create_dir_all(target)?;
    if path.is_empty() {
        folder(&mut fs, "", target, &mut done, 0)?;
        return Ok(done);
    }
    let list = fs.list(parent)?;
    let same = |e: &&Entry| e.name == name || (!matches!(v.format, Some(Format::Ext | Format::Xfs)) && e.name.to_lowercase() == name.to_lowercase());
    let entry = list.iter().find(same).with_context(|| format!("there is no /{path} in {}", v.name))?;
    one(&mut fs, parent, entry, target, &mut done, 0)?;
    Ok(done)
}

fn folder(fs: &mut Fs, path: &str, target: &Path, done: &mut Extracted, depth: usize) -> Result<()> {
    if depth > 200 {
        bail!("folders are nested too deeply");
    }
    for e in fs.list(path)? {
        one(fs, path, &e, target, done, depth)?;
    }
    Ok(())
}

fn one(fs: &mut Fs, parent: &str, e: &Entry, target: &Path, done: &mut Extracted, depth: usize) -> Result<()> {
    let path = if parent.is_empty() { e.name.clone() } else { format!("{parent}/{}", e.name) };
    // The machine may be hostile: a name must not lead out of the target.
    let safe = !matches!(e.name.as_str(), "" | "." | "..") && !e.name.contains(['/', '\\', '\0']) && !(cfg!(windows) && e.name.contains([':', '*', '?', '"', '<', '>', '|']));
    if !safe {
        done.skipped.push(format!("/{path}: a name that is not possible here"));
        return Ok(());
    }
    let to = target.join(&e.name);
    match e.kind {
        NodeKind::Symlink => done.skipped.push(format!("/{path}: a link")),
        NodeKind::Dir => {
            if let Err(err) = std::fs::create_dir(&to) {
                if !std::fs::symlink_metadata(&to).is_ok_and(|m| m.is_dir()) {
                    return Err(err).with_context(|| format!("creating {}", to.display()));
                }
            }
            if let Err(err) = folder(fs, &path, &to, done, depth + 1) {
                done.skipped.push(format!("/{path}: {err:#}"));
            }
        }
        NodeKind::File => {
            // Never over an existing file or through a link.
            let mut file = std::fs::File::create_new(&to).with_context(|| format!("creating {}", to.display()))?;
            match fs.copy(&path, &mut file) {
                Ok(n) => {
                    done.files += 1;
                    done.bytes += n;
                    if let Some(t) = e.mtime.and_then(|t| u64::try_from(t).ok()) {
                        let _ = file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(t));
                    }
                }
                Err(err) => {
                    drop(file);
                    let _ = std::fs::remove_file(&to);
                    done.skipped.push(format!("/{path}: {err:#}"));
                }
            }
        }
    }
    Ok(())
}

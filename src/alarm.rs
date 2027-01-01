//! Does a new backup look like the work of ransomware? Compares it with the one before.
//!
//! The alarm is stored in the snapshot, and retention keeps every older snapshot of the series
//! until someone clears it: the next backup would look normal again, with encrypted files on
//! both sides.

use crate::config::Config;
use crate::model::{Node, NodeKind, Snapshot};
use crate::repo::Repo;
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tracing::debug;

/// As much of a file as `looks_random` wants to see.
pub const HEAD: usize = 4096;

/// Compressed formats start with a mark of their own; encrypted data does not.
const MARKS: [&[u8]; 27] = [
    b"PK", b"\x1f\x8b", b"\xff\xd8\xff", b"\x89PNG", b"GIF8", b"%PDF", b"BZh", b"\xfd7zXZ", b"\x28\xb5\x2f\xfd", b"7z\xbc\xaf",
    b"Rar!", b"\x04\x22\x4d\x18", b"RIFF", b"OggS", b"fLaC", b"ID3", b"\x1a\x45\xdf\xa3", b"\xd0\xcf\x11\xe0", b"MSCF", b"KDMV",
    b"\x7fELF", b"MZ", b"\x03\xd9\xa2\x9a", b"wOF2", b"wOFF", b"LZIP", b"\x1f\x9d",
];

/// Whether data looks encrypted: random, without the mark of a compressed format.
pub fn looks_random(head: &[u8]) -> bool {
    let head = &head[..head.len().min(HEAD)];
    if head.len() < 1024 || MARKS.iter().any(|m| head.starts_with(m)) {
        return false;
    }
    // MP4 and its relatives, MP3 without a tag.
    if &head[4..8] == b"ftyp" || (head[0] == 0xff && head[1] & 0xe0 == 0xe0) {
        return false;
    }
    let mut counts = [0u32; 256];
    head.iter().for_each(|b| counts[*b as usize] += 1);
    let n = head.len() as f64;
    let entropy: f64 = counts.iter().filter(|c| **c > 0).map(|c| f64::from(*c) / n).map(|p| -p * p.log2()).sum();
    // Random data reaches 7.8 with 1 KiB and 7.95 with 4 KiB.
    entropy > if head.len() < 2048 { 7.7 } else { 7.85 }
}

const NOTES: [&str; 9] =
    ["decrypt", "ransom", "how_to_re", "how to re", "restore_files", "restore-my-files", "recover_files", "recover-files", "your_files"];

/// A name like "HOW_TO_DECRYPT.txt".
fn is_note(path: &str) -> bool {
    let name = name_of(path).to_lowercase();
    let text = [".txt", ".html", ".hta", ".rtf"].iter().any(|e| name.ends_with(e));
    text && NOTES.iter().any(|n| name.contains(n))
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Enough of `all` files to be no accident.
fn many(n: usize, all: usize) -> bool {
    n >= 10 && (n >= 200 || n * 20 >= all)
}

/// "docs/a.xlsx.id-7.locked" -> "docs/a.xlsx.id-7", "docs/a.xlsx", "docs/a"
fn shorter_names(path: &str) -> impl Iterator<Item = &str> {
    let start = path.len() - name_of(path).len();
    path.rmatch_indices('.').map(|(i, _)| i).filter(move |i| *i > start).map(|i| &path[..i])
}

/// Content that came from a database, disk or machine, not from a file.
fn is_dump(node: &Node) -> bool {
    !node.chunk_sizes.is_empty()
}

fn exists(path: &str) -> bool {
    // Anything but a clear "no" may be a file that just cannot be reached.
    #[cfg(windows)]
    let original = crate::restore::original_location(path);
    #[cfg(not(windows))]
    let original = Path::new("/").join(path);
    !matches!(std::fs::symlink_metadata(original), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Whether most of these files could be read before.
async fn were_readable(repo: &Repo, files: &[&Node]) -> bool {
    let step = (files.len() / 12).max(1);
    let (mut seen, mut random) = (0, 0);
    for id in files.iter().step_by(step).filter_map(|f| f.chunks.first()) {
        match repo.get_chunk(id).await {
            Ok(data) => {
                seen += 1;
                random += usize::from(looks_random(&data));
            }
            Err(e) => debug!("cannot compare with the backup before: {e:#}"),
        }
    }
    seen > 0 && random * 2 < seen
}

/// What is suspicious about the new files `nodes`. `random`: the paths that look encrypted,
/// of those that were read. `parent`: the files of the backup before.
pub async fn check_files(repo: &Repo, parent: &HashMap<String, Node>, nodes: &[Node], random: &HashSet<String>) -> Vec<String> {
    let before = parent.values().filter(|n| !is_dump(n)).count();
    if before == 0 {
        return Vec::new();
    }
    let now: HashSet<&str> = nodes.iter().map(|n| n.path.as_str()).collect();
    let gone: Vec<&str> = parent.values().filter(|n| !is_dump(n) && !now.contains(n.path.as_str())).map(|n| n.path.as_str()).collect();
    // A changed exclude or source also makes files disappear from the backup.
    let gone: HashSet<&str> = if gone.len() < 10 {
        HashSet::new()
    } else {
        let paths: Vec<String> = gone.iter().map(|p| p.to_string()).collect();
        let missing: Vec<bool> =
            tokio::task::spawn_blocking(move || paths.iter().map(|p| !exists(p)).collect()).await.unwrap_or_default();
        gone.into_iter().zip(missing).filter(|(_, m)| *m).map(|(p, _)| p).collect()
    };

    let mut out = Vec::new();
    let mut scrambled: Vec<&Node> = Vec::new();
    let mut strangers = 0;
    for path in random {
        let old = parent.get(path).or_else(|| shorter_names(path).find(|p| gone.contains(p)).and_then(|p| parent.get(p)));
        match old {
            Some(old) => scrambled.push(old),
            None => strangers += 1,
        }
    }
    scrambled.sort_by(|a, b| a.path.cmp(&b.path));
    if many(scrambled.len(), before) && were_readable(repo, &scrambled).await {
        out.push(format!("{} of {before} files were replaced by unreadable, encrypted-looking data, e.g. {}", scrambled.len(), scrambled[0].path));
    } else if gone.len().min(strangers) >= 20 && gone.len().min(strangers) * 5 >= before {
        let mut lost: Vec<&Node> = gone.iter().filter_map(|p| parent.get(*p)).collect();
        lost.sort_by(|a, b| a.path.cmp(&b.path));
        if were_readable(repo, &lost).await {
            out.push(format!("{} of {before} files are gone, and {strangers} new ones look encrypted", gone.len()));
        }
    }
    if out.is_empty() && gone.len() >= 50 && gone.len() * 2 >= before {
        out.push(format!("{} of {before} files are gone", gone.len()));
    }

    let mut notes: HashMap<&str, usize> = HashMap::new();
    for n in nodes.iter().filter(|n| n.kind == NodeKind::File && !parent.contains_key(&n.path) && is_note(&n.path)) {
        *notes.entry(name_of(&n.path)).or_default() += 1;
    }
    if let Some((name, count)) = notes.into_iter().filter(|(_, c)| *c >= 3).max_by_key(|(_, c)| *c) {
        out.push(format!("{count} folders have a new file called {name}, like a ransom note"));
    }
    out
}

/// Share of `new` that is not in `old`, by size.
fn change(new: &Node, old: &Node) -> f64 {
    let known: HashSet<&str> = old.chunks.iter().map(String::as_str).collect();
    let fresh = new.chunks.iter().zip(&new.chunk_sizes).filter(|(id, _)| !known.contains(id.as_str()));
    fresh.map(|(_, s)| f64::from(*s)).sum::<f64>() / new.size.max(1) as f64
}

/// One change makes a whole chunk new, about 1 MiB: on a small disk that is already a large share.
const MIN_DISK: u64 = 64 << 20;

fn is_disk(node: &Node) -> bool {
    is_dump(node) && node.size >= MIN_DISK && Path::new(&node.path).extension().is_some_and(|e| ["vmdk", "vhdx", "img", "raw", "qcow2", "vma"].iter().any(|x| e == *x))
}

/// Disks that suddenly changed almost completely. Needs the backup before the last as well: a
/// disk that always looks new says nothing.
pub async fn check_disks(repo: &Repo, parent: &HashMap<String, Node>, nodes: &[Node], earlier: Option<&Snapshot>) -> Vec<String> {
    let suspects: Vec<(&Node, &Node, f64)> = nodes
        .iter()
        .filter(|n| is_disk(n))
        .filter_map(|n| parent.get(&n.path).map(|old| (n, old, change(n, old))))
        .filter(|(_, _, c)| *c >= 0.8)
        .collect();
    let (false, Some(earlier)) = (suspects.is_empty(), earlier) else { return Vec::new() };
    let Ok(tree) = repo.load_tree(&earlier.id).await else { return Vec::new() };
    let usual: HashMap<&str, &Node> = tree.nodes.iter().map(|n| (n.path.as_str(), n)).collect();
    suspects
        .into_iter()
        .filter(|(_, old, _)| usual.get(old.path.as_str()).is_some_and(|before| change(old, before) <= 0.3))
        .map(|(n, _, c)| format!("{:.0}% of the disk {} changed since the last backup, as if it had been encrypted", c * 100.0, n.path))
        .collect()
}

/// Clear the alarm of a snapshot in `repo`, or in every repository of its job that has it.
/// Returns the names of the repositories where there was one.
pub async fn trust(config: &Config, snapshot: &str, repo: Option<&str>) -> Result<Vec<String>> {
    let names: Vec<&str> = match repo {
        Some(r) => vec![r],
        None => config.repositories.keys().map(String::as_str).collect(),
    };
    let (mut cleared, mut found, mut failed) = (Vec::new(), false, Vec::new());
    for name in names {
        let one = async {
            let r = crate::open_repo(config, name, false).await?;
            let snaps: Vec<_> = r.list_snapshots().await?.into_iter().filter(|s| s.id.starts_with(snapshot)).collect();
            match snaps.as_slice() {
                [] => Ok(None),
                [s] => r.clear_alarm(s).await.map(Some),
                _ => bail!("'{snapshot}' fits several snapshots; give more of the id"),
            }
        };
        match one.await {
            Ok(None) => {}
            Ok(Some(had)) => {
                found = true;
                if had {
                    cleared.push(name.to_string());
                }
            }
            Err(e) => failed.push(format!("{name}: {e:#}")),
        }
    }
    if !failed.is_empty() {
        let done = if cleared.is_empty() { String::new() } else { format!(" (cleared in {})", cleared.join(", ")) };
        bail!("the alarm could not be cleared everywhere{done}: {}", failed.join("; "));
    }
    if !found {
        bail!("there is no snapshot '{snapshot}'");
    }
    Ok(cleared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 88172645463325252u64;
        (0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x >> 24) as u8 }).collect()
    }

    #[test]
    fn tells_encrypted_from_ordinary_data() {
        for n in [1024, 1500, 2048, 4096, 100_000] {
            assert!(looks_random(&noise(n)), "{n}");
        }
        assert!(!looks_random(&noise(500)), "too little to tell");
        assert!(!looks_random("The quick brown fox. ".repeat(300).as_bytes()));
        let mut zip = noise(4096);
        zip[..4].copy_from_slice(b"PK\x03\x04");
        assert!(!looks_random(&zip));
        let base64: Vec<u8> = noise(4096).iter().map(|b| b'0' + (b & 63)).collect();
        assert!(!looks_random(&base64));
    }

    #[tokio::test]
    async fn a_disk_that_suddenly_changed() {
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap().finish();
        let repo = Repo::init("r", op, None, 2).await.unwrap();
        // 100 chunks of 1 MiB; those before `new` are as they always were.
        let disk = |round: &str, new: usize| Node {
            path: "hyperv/web/web.vhdx".into(), kind: NodeKind::File, size: 100 << 20, mode: 0, mtime: 0, mtime_nsec: 0, uid: None, gid: None, ctime_ns: None,
            chunks: (0..100).map(|i| if i < 100 - new { format!("{i}") } else { format!("{round}-{i}") }).collect(),
            chunk_sizes: vec![1 << 20; 100], link_target: None, raw_path: None, raw_link: None, same_file: None, placeholder: false, xattrs: Default::default(),
        };
        let earlier = Snapshot {
            id: Repo::new_snapshot_id(), time: chrono::Utc::now(), hostname: "h".into(), job: "j".into(), paths: vec![], tags: vec![], parent: None,
            stats: Default::default(), alarm: None,
        };
        repo.save_snapshot(&earlier, &crate::model::Tree { nodes: vec![disk("a", 0)] }).await.unwrap();
        let mut found = Vec::new();
        for (usual, now) in [(5, 95), (5, 40), (90, 95)] {
            let parent = HashMap::from([(disk("b", usual).path, disk("b", usual))]);
            found.push(check_disks(&repo, &parent, &[disk("c", now)], Some(&earlier)).await.len());
        }
        assert_eq!(found, [1, 0, 0], "sudden; a normal update; a disk that always looks new");
    }

    #[test]
    fn knows_names() {
        assert_eq!(shorter_names("d.x/a.xlsx.id.locked").collect::<Vec<_>>(), ["d.x/a.xlsx.id", "d.x/a.xlsx", "d.x/a"]);
        assert_eq!(shorter_names("d.x/.hidden").count(), 0);
        assert!(is_note("a/HOW_TO_DECRYPT.txt") && is_note("LockBit-ransomware.txt"));
        assert!(!is_note("src/decrypt.rs") && !is_note("a/notes.txt"));
        assert!(many(10, 100) && !many(9, 9) && !many(10, 1000) && many(200, 100_000));
    }
}

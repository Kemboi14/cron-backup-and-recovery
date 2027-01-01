//! Restore: full snapshot, selected paths, to the original or another location.

use crate::backup::build_globset;
use crate::meta::{decode_name, write_xattrs};
use crate::model::{Node, NodeKind, Tree};
use crate::repo::Repo;
use anyhow::{bail, Context, Result};
use futures::{StreamExt, TryStreamExt};
use globset::GlobSet;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tracing::{debug, warn};

#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    pub target: PathBuf,
    /// Glob patterns; a node is restored if it or one of its parent directories matches.
    pub include: Vec<String>,
    pub dry_run: bool,
    /// Replace existing files that differ. Unchanged files are always skipped.
    pub overwrite: bool,
    /// Read every restored file back from the disk and compare it.
    pub verify: bool,
}

#[derive(Debug, Default, Clone)]
pub struct RestoreStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub bytes: u64,
    pub skipped: u64,
    pub errors: u64,
    /// Extended attributes and ACLs that could not be set.
    pub attributes_failed: u64,
}

fn selected(include: &Option<GlobSet>, path: &str) -> bool {
    let Some(set) = include else { return true };
    if set.is_match(path) {
        return true;
    }
    let mut prefix = path;
    while let Some(idx) = prefix.rfind('/') {
        prefix = &prefix[..idx];
        if set.is_match(prefix) {
            return true;
        }
    }
    false
}

/// Number and total size of the files that a restore with these patterns would write.
pub fn selection(tree: &Tree, include: &[String]) -> Result<(u64, u64)> {
    let include = if include.is_empty() { None } else { Some(build_globset(include)?) };
    let files = tree.nodes.iter().filter(|n| n.kind == NodeKind::File && selected(&include, &n.path));
    // A file with several names needs its space once.
    let mut seen = std::collections::HashSet::new();
    Ok(files.fold((0, 0), |(n, size), f| {
        let first = f.same_file.as_deref().is_none_or(|id| seen.insert(id));
        (n + 1, if first { size + f.size } else { size })
    }))
}

/// Join a repository path onto the target, refusing anything that escapes it.
fn safe_join(target: &Path, node: &Node) -> Result<PathBuf> {
    let name = decode_name(&node.path, node.raw_path.as_deref())?;
    let rel_path = Path::new(&name);
    for c in rel_path.components() {
        match c {
            Component::Normal(_) | Component::CurDir => {}
            _ => bail!("refusing unsafe path in snapshot: {}", node.path),
        }
    }
    #[cfg(windows)]
    {
        // "name:stream" would write to a hidden stream of another file.
        if node.path.contains([':', '\\']) {
            bail!("Windows does not allow this file name: {}", node.path);
        }
        if target == Path::new("/") || target == Path::new("\\") {
            return Ok(original_location(&node.path));
        }
    }
    Ok(target.join(rel_path))
}

/// Reverse of the repository path of a Windows path: "C/x" is `C:\x`, "nas/share/x" is `\\nas\share\x`.
#[cfg(windows)]
pub(crate) fn original_location(path: &str) -> PathBuf {
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    let rest = rest.replace('/', "\\");
    if first.len() == 1 {
        PathBuf::from(format!("{first}:\\{rest}"))
    } else {
        PathBuf::from(format!("\\\\{first}\\{rest}"))
    }
}

fn system_time(node: &Node) -> SystemTime {
    UNIX_EPOCH + Duration::new(node.mtime.max(0) as u64, node.mtime_nsec)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if mode != 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

/// Restore file ownership. Must run before `set_mode`, as chown clears setuid bits.
/// Without root privileges this silently keeps the restoring user as owner.
#[cfg(unix)]
fn set_owner(path: &Path, node: &Node) {
    if node.uid.is_none() && node.gid.is_none() {
        return;
    }
    let _ = if node.kind == NodeKind::Symlink {
        std::os::unix::fs::lchown(path, node.uid, node.gid)
    } else {
        std::os::unix::fs::chown(path, node.uid, node.gid)
    };
}

#[cfg(not(unix))]
fn set_owner(_path: &Path, _node: &Node) {}

/// Set everything but the times; returns the number of attributes that failed.
/// The order matters: chown clears setuid bits and capabilities, and setting attributes
/// needs write access, which the final mode may not grant.
fn set_metadata(path: &Path, node: &Node) -> u64 {
    set_owner(path, node);
    let failed = write_xattrs(path, node);
    set_mode(path, node.mode);
    failed
}

fn set_mtime(path: &Path, node: &Node) {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS to open a folder
        std::fs::OpenOptions::new().access_mode(0x100).custom_flags(0x0200_0000).open(path)
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(path);
    if let Ok(f) = file {
        let _ = f.set_modified(system_time(node));
    }
}

fn is_unchanged(dest: &Path, node: &Node) -> bool {
    match std::fs::symlink_metadata(dest) {
        Ok(md) if md.is_file() => {
            md.len() == node.size
                && md
                    .modified()
                    .map(|t| t == system_time(node))
                    .unwrap_or(false)
        }
        _ => false,
    }
}

/// Whether something else is there. Asks the folder around it, which does not touch a share in it.
fn is_no_folder(path: &Path) -> bool {
    let around = path.parent().and_then(|p| std::fs::read_dir(p).ok());
    let found = around.into_iter().flatten().flatten().find(|e| Some(e.file_name().as_os_str()) == path.file_name());
    match found.and_then(|e| e.file_type().ok()) {
        Some(kind) if kind.is_symlink() => !path.is_dir(),
        Some(kind) => !kind.is_dir(),
        None => false,
    }
}

/// Make a folder to mount something in. One that is there may have a share in it right now: that is
/// not ours to change, and even looking at it could wait forever.
fn restore_placeholder(dest: &Path, node: &Node, made: &mut u64, errors: &mut u64) -> u64 {
    if let Some(parent) = dest.parent() {
        // If this fails, so does the next step.
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::create_dir(dest) {
        Ok(()) => {
            *made += 1;
            return set_metadata(dest, node);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && !is_no_folder(dest) => {}
        Err(e) => {
            warn!("{}: {e}", dest.display());
            *errors += 1;
        }
    }
    0
}

enum FileOutcome {
    Restored { bytes: u64, attributes_failed: u64 },
    Skipped,
}

/// Create a temporary file only the current user can read. An existing file (or a symlink
/// planted by someone else) is removed, never written through.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    crate::windows::make_writable(path);
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

async fn restore_file(repo: &Repo, node: &Node, dest: PathBuf, opts: &RestoreOptions) -> Result<FileOutcome> {
    if is_unchanged(&dest, node) {
        if opts.overwrite {
            // The content is right, but permissions may have changed since the backup.
            set_metadata(&dest, node);
        }
        return Ok(FileOutcome::Skipped);
    }
    if !opts.overwrite && std::fs::symlink_metadata(&dest).is_ok() {
        return Ok(FileOutcome::Skipped);
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    // Built from the exact name: similar names may be restored at the same time.
    let mut name = std::ffi::OsString::from(".");
    name.push(dest.file_name().context("the snapshot has a file without a name")?);
    name.push(".cbr-partial");
    let tmp = dest.with_file_name(name);
    let res = write_file(repo, node, &tmp, &dest, opts.verify).await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res
}

/// Give a file that was just restored one more name. False if that does not work here: then it is
/// restored as a file of its own.
fn link_file(first: &Path, node: &Node, dest: &Path, overwrite: bool) -> bool {
    // The first one may have been left as it was, with other content.
    if !is_unchanged(first, node) {
        return false;
    }
    if std::fs::symlink_metadata(dest).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let id = |p: &Path| std::fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()));
            if id(first) == id(dest) {
                return true; // renaming would do nothing, and leave the other name behind
            }
        }
        if !overwrite {
            return false;
        }
    }
    let Some(name) = dest.file_name() else { return false };
    let mut tmp = std::ffi::OsString::from(".");
    tmp.push(name);
    tmp.push(".cbr-partial");
    let tmp = dest.with_file_name(tmp);
    let _ = std::fs::remove_file(&tmp);
    let _ = dest.parent().map(std::fs::create_dir_all);
    let done = std::fs::hard_link(first, &tmp).and_then(|()| std::fs::rename(&tmp, dest));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done.is_ok()
}

async fn write_file(repo: &Repo, node: &Node, tmp: &Path, dest: &Path, verify: bool) -> Result<FileOutcome> {
    let file = create_private(tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let mut file = tokio::fs::File::from_std(file);
    let mut written = 0u64;
    // Owned ids: with borrowed ones the compiler cannot prove that this future is `Send`.
    let mut chunks = futures::stream::iter(node.chunks.clone())
        .map(|id| async move { repo.get_chunk(&id).await })
        .buffered(4);
    let mut hash = blake3::Hasher::new();
    while let Some(data) = chunks.next().await {
        let data = data?;
        if verify {
            hash.update(&data);
        }
        // Leave holes for empty areas of disk images.
        if data.len() >= 4096 && data.iter().all(|b| *b == 0) {
            file.seek(std::io::SeekFrom::Current(data.len() as i64)).await?;
        } else {
            file.write_all(&data).await?;
        }
        written += data.len() as u64;
    }
    file.set_len(written).await?; // a hole at the end
    file.flush().await?;
    let std_file = file.into_std().await;
    std_file.sync_all()?;
    let _ = std_file.set_modified(system_time(node));
    drop(std_file);
    if verify {
        let path = tmp.to_path_buf();
        let found = tokio::task::spawn_blocking(move || -> std::io::Result<blake3::Hash> {
            let mut hash = blake3::Hasher::new();
            std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
            Ok(hash.finalize())
        })
        .await??;
        if written != node.size || found != hash.finalize() {
            bail!("the restored file differs from the backup");
        }
    }
    let attributes_failed = set_metadata(tmp, node);
    #[cfg(windows)]
    crate::windows::make_writable(dest);
    tokio::fs::rename(tmp, dest)
        .await
        .with_context(|| format!("moving into place {}", dest.display()))?;
    Ok(FileOutcome::Restored { bytes: written, attributes_failed })
}

pub async fn restore(repo: &Repo, snapshot_id: &str, opts: &RestoreOptions) -> Result<RestoreStats> {
    let _awake = crate::awake::stay_awake();
    let tree = repo.load_tree(snapshot_id).await?;
    let include = if opts.include.is_empty() {
        None
    } else {
        Some(build_globset(&opts.include)?)
    };
    let nodes: Vec<&Node> = tree.nodes.iter().filter(|n| selected(&include, &n.path)).collect();
    if nodes.is_empty() {
        bail!("nothing in the snapshot matches the include patterns");
    }
    let mut stats = RestoreStats::default();

    if opts.dry_run {
        for n in &nodes {
            println!("{}", safe_join(&opts.target, n)?.display());
            match n.kind {
                NodeKind::File => {
                    stats.files += 1;
                    stats.bytes += n.size;
                }
                NodeKind::Dir => stats.dirs += 1,
                NodeKind::Symlink => stats.symlinks += 1,
            }
        }
        return Ok(stats);
    }

    std::fs::create_dir_all(&opts.target)
        .with_context(|| format!("creating {}", opts.target.display()))?;

    // 1. directories
    for n in nodes.iter().filter(|n| n.kind == NodeKind::Dir) {
        let dest = safe_join(&opts.target, n)?;
        if n.placeholder {
            let failed = restore_placeholder(&dest, n, &mut stats.dirs, &mut stats.errors);
            stats.attributes_failed += failed;
            continue;
        }
        match std::fs::create_dir_all(&dest) {
            Ok(()) => stats.dirs += 1,
            Err(e) => {
                warn!("{}: {e}", dest.display());
                stats.errors += 1;
            }
        }
    }

    // 2. files, in parallel
    let files: Vec<(usize, PathBuf)> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.kind == NodeKind::File)
        .map(|(i, n)| Ok((i, safe_join(&opts.target, n)?)))
        .collect::<Result<_>>()?;
    let all = &nodes;
    // Of files with several names, first one, then the other names.
    let mut firsts: std::collections::HashMap<&str, PathBuf> = Default::default();
    let mut names = Vec::new();
    let files: Vec<_> = files
        .into_iter()
        .filter(|(i, dest)| {
            let Some(id) = all[*i].same_file.as_deref() else { return true };
            if let Some(first) = firsts.get(id) {
                names.push((*i, first.clone(), dest.clone()));
                return false;
            }
            firsts.insert(id, dest.clone());
            true
        })
        .collect();
    let mut results: Vec<(PathBuf, Result<FileOutcome>)> = futures::stream::iter(files)
        .map(|(i, dest)| async move {
            let r = restore_file(repo, all[i], dest.clone(), opts).await;
            Ok::<_, anyhow::Error>((dest, r))
        })
        .buffer_unordered(repo.concurrency)
        .try_collect()
        .await?;
    for (i, first, dest) in names {
        let r = match link_file(&first, all[i], &dest, opts.overwrite) {
            true => Ok(FileOutcome::Restored { bytes: 0, attributes_failed: 0 }),
            false => restore_file(repo, all[i], dest.clone(), opts).await,
        };
        results.push((dest, r));
    }
    for (dest, r) in results {
        match r {
            Ok(FileOutcome::Restored { bytes, attributes_failed }) => {
                stats.attributes_failed += attributes_failed;
                stats.files += 1;
                stats.bytes += bytes;
                debug!("restored {}", dest.display());
            }
            Ok(FileOutcome::Skipped) => stats.skipped += 1,
            Err(e) => {
                warn!("{}: {e:#}", dest.display());
                stats.errors += 1;
            }
        }
    }

    // 3. symlinks
    for n in nodes.iter().filter(|n| n.kind == NodeKind::Symlink) {
        let dest = safe_join(&opts.target, n)?;
        let Some(target) = &n.link_target else { continue };
        let target = decode_name(target, n.raw_link.as_deref())?;
        if std::fs::symlink_metadata(&dest).is_ok() {
            if !opts.overwrite {
                stats.skipped += 1;
                continue;
            }
            let _ = std::fs::remove_file(&dest);
        }
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        #[cfg(unix)]
        let res = std::os::unix::fs::symlink(target, &dest);
        #[cfg(windows)]
        let res = {
            // Files and folders were restored before, so the kind of the target is known.
            let is_dir = dest.parent().is_some_and(|p| p.join(&target).is_dir());
            if is_dir {
                std::os::windows::fs::symlink_dir(&target, &dest)
                    .or_else(|e| if crate::windows::junction(Path::new(&target), &dest) { Ok(()) } else { Err(e) })
            } else {
                std::os::windows::fs::symlink_file(&target, &dest)
            }
        };
        match res {
            Ok(()) => {
                set_owner(&dest, n);
                stats.attributes_failed += write_xattrs(&dest, n);
                stats.symlinks += 1;
            }
            Err(e) => {
                warn!("{}: {e}", dest.display());
                stats.errors += 1;
            }
        }
    }

    // 4. directory metadata, deepest first (writing files changes dir mtimes)
    let mut dirs: Vec<&&Node> = nodes.iter().filter(|n| n.kind == NodeKind::Dir && !n.placeholder).collect();
    dirs.sort_by_key(|n| std::cmp::Reverse(n.path.matches('/').count()));
    for n in dirs {
        let dest = safe_join(&opts.target, n)?;
        stats.attributes_failed += set_metadata(&dest, n);
        set_mtime(&dest, n);
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escaping_paths() {
        let node = |path: &str, raw: Option<&[u8]>| -> Node {
            serde_json::from_value(serde_json::json!({
                "path": path, "kind": "file", "raw_path": raw.map(hex::encode)
            }))
            .unwrap()
        };
        let t = Path::new("/restore");
        assert!(safe_join(t, &node("home/a/b.txt", None)).is_ok());
        assert!(safe_join(t, &node("../etc/passwd", None)).is_err());
        assert!(safe_join(t, &node("home/../../x", None)).is_err());
        #[cfg(unix)]
        for raw in [&b"../\xff"[..], b"/etc/\xff"] {
            assert!(safe_join(t, &node("harmless", Some(raw))).is_err());
        }
    }

    #[test]
    fn a_folder_with_a_share_stays_as_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let node: Node = serde_json::from_value(serde_json::json!({"path": "srv/share", "kind": "dir", "mode": 0o755, "placeholder": true})).unwrap();
        let dest = tmp.path().join("srv/share");
        let (mut made, mut errors) = (0, 0);
        restore_placeholder(&dest, &node, &mut made, &mut errors);
        assert!(dest.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = || std::fs::metadata(&dest).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode(), 0o755);
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o2770)).unwrap();
            restore_placeholder(&dest, &node, &mut made, &mut errors);
            assert_eq!(mode(), 0o2770);
        }
        restore_placeholder(&dest, &node, &mut made, &mut errors);
        assert_eq!((made, errors), (1, 0));
        // A file is no place for a share.
        std::fs::remove_dir(&dest).unwrap();
        std::fs::write(&dest, "x").unwrap();
        restore_placeholder(&dest, &node, &mut made, &mut errors);
        assert_eq!((made, errors), (1, 1));
    }

    #[test]
    fn a_file_with_two_names_needs_its_space_once() {
        let node = |path: &str, same: Option<&str>| -> Node {
            serde_json::from_value(serde_json::json!({"path": path, "kind": "file", "size": 10, "same_file": same})).unwrap()
        };
        let tree = Tree { nodes: vec![node("a", Some("1:2")), node("b", Some("1:2")), node("c", Some("1:3")), node("d", None), node("e", None)] };
        assert_eq!(selection(&tree, &[]).unwrap(), (5, 40));
        assert_eq!(selection(&tree, &["b".into()]).unwrap(), (1, 10));
    }

    #[test]
    fn include_matches_parents() {
        let set = Some(build_globset(&["home/alice/docs".to_string()]).unwrap());
        assert!(selected(&set, "home/alice/docs"));
        assert!(selected(&set, "home/alice/docs/a/b.txt"));
        assert!(!selected(&set, "home/alice/music/x.mp3"));
    }
}

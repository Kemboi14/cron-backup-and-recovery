//! Incremental-forever, deduplicated backup.
//!
//! A blocking scanner thread walks the sources, splits files into content-defined
//! chunks (FastCDC), hashes, compresses and encrypts new chunks and streams them to
//! the async side, which uploads them in parallel. Files whose size and mtime match
//! the parent snapshot are not read again (changed-block style incrementals).

use crate::crypto::Keys;
use crate::database::{self, DatabaseConfig};
use crate::hypervisor::{HypervConfig, ProxmoxConfig, VsphereConfig};
use crate::image::{DiskConfig, MachineConfig};
use crate::meta::{encode_name, read_xattrs};
use crate::model::{Node, NodeKind, Snapshot, SnapshotStats, Tree};
use crate::repo::{hostname, ChunkerParams, LockGuard, Repo};
use crate::walk::Walk;
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Default)]
pub struct BackupOptions {
    pub job: String,
    pub sources: Vec<PathBuf>,
    pub exclude: Vec<String>,
    pub tags: Vec<String>,
    pub one_file_system: bool,
    /// Linux: skip what is mounted from elsewhere. See `mounts`.
    pub local_only: bool,
    pub extras: Vec<Extra>,
    /// Windows: read from a shadow copy.
    pub vss: bool,
    /// Look for signs of ransomware.
    pub watch: bool,
    /// Updated while the backup runs, for live display.
    pub progress: Option<Arc<Progress>>,
}

/// Something to back up that is not a file or folder.
#[derive(Debug, Clone)]
pub enum Extra {
    Database(Box<DatabaseConfig>),
    Disk(DiskConfig),
    Machine(MachineConfig),
    Vsphere(VsphereConfig),
    Hyperv(HypervConfig),
    Proxmox(ProxmoxConfig),
    /// Read a file or pipe once, from start to end.
    Stream { path: String, from: PathBuf },
}

impl Extra {
    /// Name for people.
    pub fn label(&self) -> String {
        match self {
            Extra::Database(d) => d.label(),
            Extra::Disk(d) => d.label(),
            Extra::Machine(m) => m.label(),
            Extra::Vsphere(v) => v.label(),
            Extra::Hyperv(v) => v.label(),
            Extra::Proxmox(v) => v.label(),
            Extra::Stream { from, .. } => from.display().to_string(),
        }
    }

    /// Path in the snapshot.
    pub fn repo_path(&self) -> String {
        match self {
            Extra::Database(d) => d.repo_path(),
            Extra::Disk(d) => d.repo_path(),
            Extra::Machine(m) => m.repo_path(),
            Extra::Vsphere(v) => v.repo_path(),
            Extra::Hyperv(v) => v.repo_path(),
            Extra::Proxmox(v) => v.repo_path(),
            Extra::Stream { path, .. } => path.clone(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Extra::Database(d) => d.validate(),
            Extra::Disk(d) => d.validate(),
            Extra::Machine(m) => m.validate(),
            Extra::Vsphere(v) => v.validate(),
            Extra::Hyperv(v) => v.validate(),
            Extra::Proxmox(v) => v.validate(),
            Extra::Stream { .. } => Ok(()),
        }
    }

    /// `report` takes problems that do not stop the backup.
    fn dump(&self, store: database::Store<'_>, report: Report<'_>) -> Result<()> {
        match self {
            Extra::Database(d) => database::dump(d, store),
            Extra::Disk(d) => d.dump(store),
            Extra::Machine(m) => m.dump(store),
            Extra::Vsphere(v) => v.dump(store, report),
            Extra::Hyperv(v) => v.dump(store, report),
            Extra::Proxmox(v) => v.dump(store, report),
            Extra::Stream { path, from } => {
                let mut file = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
                store(path, &mut file).map(|_| ())
            }
        }
    }
}

/// Something that went wrong without stopping the backup.
#[derive(Debug, Clone)]
pub struct Problem {
    pub text: String,
    /// Something is missing in the snapshot. Older ones must not be deleted in its favour.
    pub incomplete: bool,
}

/// Fails when the backup was stopped.
pub type Report<'a> = &'a mut dyn FnMut(Problem) -> Result<()>;

/// Live counters of a running backup.
#[derive(Debug, Default)]
pub struct Progress {
    pub files: AtomicU64,
    /// Logical size of the files handled so far.
    pub bytes: AtomicU64,
    pub uploaded_bytes: AtomicU64,
    pub problems: Mutex<Vec<Problem>>,
}

enum Msg {
    Upload {
        id: String,
        raw_len: u64,
        sealed: Vec<u8>,
    },
    Node {
        node: Node,
        unchanged: bool,
        /// It was read and looks encrypted.
        scrambled: bool,
    },
    Error(String),
    Problem(Problem),
}

pub fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for p in patterns {
        builder.add(Glob::new(p).with_context(|| format!("invalid pattern '{p}'"))?);
    }
    Ok(builder.build()?)
}

fn is_excluded(set: &GlobSet, path: &Path) -> bool {
    !set.is_empty()
        && (set.is_match(path) || path.file_name().is_some_and(|n| set.is_match(n)))
}

/// Repository path of a Windows path: `C:\Users\x` is `C/Users/x`, `\\server\share` is `server/share`.
fn windows_repo_path(path: &str) -> String {
    let path = simplify(path).replace('\\', "/");
    let path = path.trim_start_matches('/').trim_end_matches('/');
    match path.split_once(':') {
        Some((drive, rest)) if drive.len() == 1 => format!("{}{rest}", drive.to_uppercase()),
        _ => path.to_string(),
    }
}

/// Remove the `\\?\` that Windows puts before full paths. Patterns are written without it.
fn simplify(path: &str) -> String {
    match path.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => rest.to_string(),
        },
        None => path.to_string(),
    }
}

/// Repository path of a source path: absolute path without the leading '/'. The second
/// part holds the exact bytes (hex) of a path that is not valid UTF-8.
pub fn repo_path(path: &Path) -> (String, Option<String>) {
    let (text, raw) = encode_name(path.strip_prefix("/").unwrap_or(path).as_os_str());
    if cfg!(windows) {
        return (windows_repo_path(&text), None);
    }
    (text, raw)
}

#[cfg(unix)]
fn mode_of(md: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_of(md: &std::fs::Metadata) -> u32 {
    if md.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

fn mtime_of(md: &std::fs::Metadata) -> (i64, u32) {
    match md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
        Some(d) => (d.as_secs() as i64, d.subsec_nanos()),
        None => (0, 0),
    }
}

/// Run a backup and store a new snapshot.
pub async fn backup(repo: &Repo, opts: &BackupOptions) -> Result<Snapshot> {
    let lock = repo.lock(false, "backup").await?;
    let result = backup_inner(repo, opts, &lock).await;
    if let Err(e) = repo.unlock(lock).await {
        warn!("could not remove lock: {e:#}");
    }
    result
}

async fn backup_inner(repo: &Repo, opts: &BackupOptions, lock: &LockGuard) -> Result<Snapshot> {
    let started = Instant::now();
    let mut sources = Vec::new();
    for s in &opts.sources {
        let abs = std::fs::canonicalize(s)
            .with_context(|| format!("source {} is not accessible", s.display()))?;
        sources.push(match abs.to_str() {
            Some(text) if cfg!(windows) => PathBuf::from(simplify(text)),
            _ => abs,
        });
    }
    let host = hostname();

    // Parent snapshot = latest snapshot of the same job on this host. Only files need it.
    let snapshots = if sources.is_empty() && !opts.watch { Vec::new() } else { repo.list_snapshots().await? };
    let parent = snapshots
        .iter()
        .rev()
        .find(|s| s.job == opts.job && s.hostname == host)
        .cloned();
    let parent_files: Arc<HashMap<String, Node>> = Arc::new(match &parent {
        Some(p) => match repo.load_tree(&p.id).await {
            Ok(tree) => tree
                .nodes
                .into_iter()
                .filter(|n| n.kind == NodeKind::File)
                .map(|n| (n.path.clone(), n))
                .collect(),
            Err(e) => {
                warn!("cannot load parent snapshot {}: {e:#}; doing a full scan", p.short_id());
                HashMap::new()
            }
        },
        None => HashMap::new(),
    });
    if let Some(p) = &parent {
        info!("incremental backup, parent snapshot {}", p.short_id());
    } else if !sources.is_empty() {
        info!("full backup (no previous snapshot for job '{}')", opts.job);
    }

    let known = Arc::new(repo.list_chunks().await?);
    debug!("repository holds {} chunks", known.len());
    let excludes = build_globset(&opts.exclude)?;

    let (tx, mut rx) = mpsc::channel::<Msg>(repo.concurrency * 2);
    let shared = Arc::new(Shared {
        keys: repo.keys.clone(),
        chunker: repo.meta.chunker.clone(),
        known,
        uploaded: Mutex::new(HashSet::new()),
        tx,
    });
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 8);
    debug!("using {workers} chunking threads");
    let foreign = if opts.local_only { crate::mounts::foreign()? } else { HashMap::new() };
    let borders = Borders { one_file_system: opts.one_file_system, foreign };
    let scan_sources = sources.clone();
    let extras = opts.extras.clone();
    let vss = opts.vss;
    let previous = parent_files.clone();
    let producer = tokio::task::spawn_blocking(move || {
        // First, so that a database that cannot be backed up fails the job early.
        let dumps = dump_extras(&extras, &shared)?;
        let (sources, _shadow) = read_from(scan_sources, vss)?;
        scan(sources, dumps, excludes, borders, previous, shared, workers)
    });

    let progress = opts.progress.clone().unwrap_or_default();
    let mut stats = SnapshotStats::default();
    let mut nodes = Vec::new();
    let mut random = HashSet::new();
    progress.problems.lock().unwrap().clear();
    let mut uploads = FuturesUnordered::new();
    let received: Result<()> = async {
    loop {
        tokio::select! {
            Some(res) = uploads.next(), if !uploads.is_empty() => res?,
            msg = rx.recv(), if uploads.len() < repo.concurrency => match msg {
                None => break,
                Some(Msg::Upload { id, raw_len, sealed }) => {
                    stats.new_chunks += 1;
                    stats.new_bytes += raw_len;
                    stats.stored_bytes += sealed.len() as u64;
                    progress.uploaded_bytes.store(stats.stored_bytes, Ordering::Relaxed);
                    uploads.push(async move { repo.put_chunk(&id, sealed).await });
                }
                Some(Msg::Node { node, unchanged, scrambled }) => {
                    if scrambled {
                        random.insert(node.path.clone());
                    }
                    match node.kind {
                        NodeKind::File => {
                            stats.files += 1;
                            stats.total_bytes += node.size;
                            if unchanged { stats.unchanged_files += 1; }
                            progress.files.store(stats.files, Ordering::Relaxed);
                            progress.bytes.store(stats.total_bytes, Ordering::Relaxed);
                        }
                        NodeKind::Dir => stats.dirs += 1,
                        NodeKind::Symlink => stats.symlinks += 1,
                    }
                    nodes.push(node);
                }
                Some(Msg::Error(e)) => {
                    warn!("{e}");
                    stats.errors += 1;
                }
                Some(Msg::Problem(p)) => {
                    warn!("{}", p.text);
                    progress.problems.lock().unwrap().push(p);
                }
            }
        }
    }
    while let Some(res) = uploads.next().await {
        res?;
    }
    Ok(())
    }
    .await;
    // Also after an error: it may have to delete a snapshot of a virtual machine.
    drop(rx);
    let produced = producer.await.context("scanner thread panicked")?;
    received?;
    produced?;

    nodes.sort_by(|a, b| a.path.cmp(&b.path));
    let mut signs = Vec::new();
    if let (true, Some(p)) = (opts.watch, &parent) {
        let earlier = snapshots.iter().rev().filter(|s| s.job == p.job && s.hostname == p.hostname).nth(1);
        signs = crate::alarm::check_files(repo, &parent_files, &nodes, &random).await;
        signs.extend(crate::alarm::check_disks(repo, &parent_files, &nodes, earlier).await);
    }
    stats.duration_secs = started.elapsed().as_secs_f64();
    let snapshot = Snapshot {
        id: Repo::new_snapshot_id(),
        time: Utc::now(),
        hostname: host,
        job: opts.job.clone(),
        paths: sources
            .iter()
            .map(|p| p.display().to_string())
            .chain(opts.extras.iter().map(Extra::label))
            .collect(),
        tags: opts.tags.clone(),
        parent: parent.map(|p| p.id),
        stats,
        alarm: (!signs.is_empty()).then(|| signs.join("; ")),
    };
    repo.ensure_locked(lock).await?;
    repo.save_snapshot(&snapshot, &Tree { nodes }).await?;
    Ok(snapshot)
}

/// State shared by the directory walker and the chunking workers.
struct Shared {
    keys: Keys,
    chunker: ChunkerParams,
    /// Chunks already in the repository when the backup started.
    known: Arc<HashSet<String>>,
    /// Chunks queued for upload during this backup.
    uploaded: Mutex<HashSet<String>>,
    tx: mpsc::Sender<Msg>,
}

impl Shared {
    fn send(&self, m: Msg) -> Result<()> {
        self.tx.blocking_send(m).map_err(|_| anyhow!("backup aborted"))
    }

    fn have_chunk(&self, id: &str) -> bool {
        self.known.contains(id) || self.uploaded.lock().unwrap().contains(id)
    }
}

/// A source folder and where to read it: the same place, or in a shadow copy.
struct Source {
    path: PathBuf,
    read: PathBuf,
}

impl Source {
    /// The original path of something found below `read`.
    fn original(&self, found: &Path) -> PathBuf {
        match found.strip_prefix(&self.read) {
            Ok(rest) if self.read != self.path && rest.as_os_str().is_empty() => self.path.clone(),
            Ok(rest) if self.read != self.path => self.path.join(rest),
            _ => found.to_path_buf(),
        }
    }
}

#[cfg(windows)]
type Shadow = Vec<crate::windows::ShadowCopy>;
#[cfg(not(windows))]
type Shadow = ();

/// Decide where to read the sources. The shadow copies exist until the second value is dropped.
fn read_from(paths: Vec<PathBuf>, vss: bool) -> Result<(Vec<Source>, Shadow)> {
    #[cfg(windows)]
    if vss && !paths.is_empty() {
        let (read, shadow) = crate::windows::shadow_paths(&paths)?;
        return Ok((paths.into_iter().zip(read).map(|(path, read)| Source { path, read }).collect(), shadow));
    }
    let _ = vss;
    let sources = paths.into_iter().map(|p| Source { read: p.clone(), path: p }).collect();
    Ok((sources, Shadow::default()))
}

/// Stream databases and images into the repository; returns their paths in the snapshot.
fn dump_extras(extras: &[Extra], shared: &Shared) -> Result<HashSet<String>> {
    let mut paths = HashSet::new();
    for extra in extras {
        extra.dump(&mut |path, reader| {
            let Chunks { ids: chunks, sizes: chunk_sizes, size, .. } = chunk_reader(reader, shared)?;
            let now = Utc::now();
            paths.insert(path.to_string());
            shared.send(Msg::Node {
                node: Node {
                    path: path.to_string(),
                    kind: NodeKind::File,
                    size,
                    mode: 0o600,
                    mtime: now.timestamp(),
                    mtime_nsec: 0,
                    uid: None,
                    gid: None,
                    ctime_ns: None,
                    chunks,
                    chunk_sizes,
                    link_target: None,
                    raw_path: None,
                    raw_link: None,
                    same_file: None,
                    placeholder: false,
                    xattrs: Default::default(),
                },
                unchanged: false,
                scrambled: false,
            })?;
            Ok(size)
        }, &mut |problem| shared.send(Msg::Problem(problem)))?;
    }
    Ok(paths)
}

/// Where to stop while walking down from a source.
struct Borders {
    one_file_system: bool,
    /// Places where file systems are mounted that do not belong to this computer, and their type.
    foreign: HashMap<PathBuf, String>,
}

/// The folder where something is mounted that is not in the backup: the system needs it to exist. Made
/// up, because looking at it could wait forever for a server that is gone.
fn mount_point(path: &Path) -> Node {
    let (rel, raw_path) = repo_path(path);
    let for_all = matches!(rel.as_str(), "tmp" | "var/tmp" | "dev/shm");
    Node {
        path: rel,
        kind: NodeKind::Dir,
        size: 0,
        mode: if for_all { 0o1777 } else { 0o755 },
        mtime: 0,
        mtime_nsec: 0,
        uid: Some(0),
        gid: Some(0),
        ctime_ns: None,
        chunks: Vec::new(),
        chunk_sizes: Vec::new(),
        link_target: None,
        raw_path,
        raw_link: None,
        same_file: None,
        placeholder: true,
        xattrs: Default::default(),
    }
}

/// A file to read, and the device it was found on.
type Work = (PathBuf, Node, Option<u64>);
type WorkQueue = Arc<Mutex<std_mpsc::Receiver<Work>>>;

/// Walk the sources on this thread; read, chunk and seal files on `workers` threads.
fn scan(
    sources: Vec<Source>,
    dumps: HashSet<String>,
    excludes: GlobSet,
    borders: Borders,
    parent: Arc<HashMap<String, Node>>,
    shared: Arc<Shared>,
    workers: usize,
) -> Result<()> {
    let (work_tx, work_rx) = std_mpsc::sync_channel::<Work>(workers * 4);
    let queue: WorkQueue = Arc::new(Mutex::new(work_rx));
    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let queue = queue.clone();
            let shared = shared.clone();
            std::thread::spawn(move || chunk_worker(queue, shared))
        })
        .collect();
    drop(queue);

    let mut result = walk(sources, dumps, excludes, borders, parent, &shared, &work_tx);
    drop(work_tx); // workers stop when the queue is drained
    for h in handles {
        let r = h.join().map_err(|_| anyhow!("chunking thread panicked"))?;
        if result.is_ok() {
            result = r;
        }
    }
    result
}

fn chunk_worker(queue: WorkQueue, shared: Arc<Shared>) -> Result<()> {
    loop {
        let next = queue.lock().unwrap().recv();
        let Ok((path, mut node, device)) = next else { return Ok(()) };
        match chunk_file(&path, &shared) {
            Ok(Chunks { ids, size, scrambled, .. }) => {
                node.chunks = ids;
                // The file may have grown or shrunk since it was scanned.
                node.size = size;
                shared.send(Msg::Node { node, unchanged: false, scrambled })?;
            }
            Err(err) if err.downcast_ref().is_some_and(|e| was_deleted(&path, device, e)) => {
                debug!("{}: deleted during the backup", path.display());
            }
            Err(err) => shared.send(Msg::Error(format!("{}: {err:#}", path.display())))?,
        }
    }
}

/// Whether someone deleted this since it was found, which is normal on a busy computer. If the folder
/// around it is gone too, or on another device than before, it may be a disk that was taken away.
fn was_deleted(path: &Path, device: Option<u64>, err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
        && path.parent().is_some_and(|p| p.is_dir() && (device.is_none() || device_of(p) == device))
}

#[cfg(unix)]
fn owner_of(md: &std::fs::Metadata) -> (Option<u32>, Option<u32>) {
    use std::os::unix::fs::MetadataExt;
    (Some(md.uid()), Some(md.gid()))
}

#[cfg(unix)]
fn ctime_of(md: &std::fs::Metadata) -> Option<i64> {
    use std::os::unix::fs::MetadataExt;
    md.ctime().checked_mul(1_000_000_000)?.checked_add(md.ctime_nsec())
}

/// Names a file that has several names.
#[cfg(unix)]
fn same_file(md: &std::fs::Metadata) -> Option<Box<str>> {
    use std::os::unix::fs::MetadataExt;
    (md.nlink() > 1).then(|| format!("{:x}:{:x}", md.dev(), md.ino()).into())
}

#[cfg(not(unix))]
fn same_file(_md: &std::fs::Metadata) -> Option<Box<str>> {
    None
}

#[cfg(not(unix))]
fn ctime_of(_md: &std::fs::Metadata) -> Option<i64> {
    None
}

#[cfg(not(unix))]
fn owner_of(_md: &std::fs::Metadata) -> (Option<u32>, Option<u32>) {
    (None, None)
}

/// On Windows, other file systems in a folder look like links, which are not followed anyway.
#[cfg(unix)]
pub(crate) fn device_of(path: &Path) -> Option<u64> {
    std::fs::symlink_metadata(path).ok().map(|md| std::os::unix::fs::MetadataExt::dev(&md))
}

#[cfg(not(unix))]
pub(crate) fn device_of(_path: &Path) -> Option<u64> {
    None
}

#[cfg(unix)]
fn device_in(md: &std::fs::Metadata) -> Option<u64> {
    Some(std::os::unix::fs::MetadataExt::dev(md))
}

#[cfg(not(unix))]
fn device_in(_md: &std::fs::Metadata) -> Option<u64> {
    None
}

/// Have a disk of this computer mounted that is mounted only on demand. Shares stay as they are.
fn wake(place: &Path, borders: &mut Borders, excludes: &GlobSet, shared: &Shared) -> Result<()> {
    // With `one_file_system` or a pattern like `/disk/*`, nothing of it is wanted.
    if borders.one_file_system || borders.foreign.get(place).map(String::as_str) != Some(crate::mounts::ON_DEMAND) || is_excluded(excludes, &place.join("any")) {
        return Ok(());
    }
    let disk = match crate::mounts::idle(place) {
        crate::mounts::Idle::Disk(disk) => disk,
        crate::mounts::Idle::Foreign => return Ok(()),
        // Not mounted: it could be a share whose server is gone.
        crate::mounts::Idle::Unknown => {
            let text = format!("{}: systemd does not say what it mounts there. If it is a disk, its files are not in this backup. If it is not needed, exclude it", place.display());
            return shared.send(Msg::Problem(Problem { text, incomplete: true }));
        }
    };
    let _ = std::fs::read_dir(place);
    borders.foreign = crate::mounts::foreign()?;
    let looked = std::fs::read_dir(place).map(drop);
    if looked.is_err() || borders.foreign.contains_key(place) {
        let why = looked.err().map(|e| format!(" ({e})")).unwrap_or_default();
        let text = format!("{}: {disk} could not be mounted or read{why}, so its files are not in this backup. If it is not needed, exclude it", place.display());
        shared.send(Msg::Problem(Problem { text, incomplete: true }))?;
    }
    Ok(())
}

fn walk(
    sources: Vec<Source>,
    dumps: HashSet<String>,
    excludes: GlobSet,
    mut borders: Borders,
    parent: Arc<HashMap<String, Node>>,
    shared: &Shared,
    work: &std_mpsc::SyncSender<Work>,
) -> Result<()> {
    let mut seen: HashSet<String> = HashSet::new();
    let named: HashSet<PathBuf> = sources.iter().map(|s| s.read.clone()).collect();
    for src in sources {
        let mut skipped = Vec::new();
        let device = device_of(&src.read);
        let mut walker = Walk::new(&src.read);
        while let Some(found) = walker.next() {
            let entry = match found {
                Ok(e) => e,
                Err((path, err, device)) if path != src.read && was_deleted(&path, device, &err) => continue,
                Err((path, err, _)) => {
                    shared.send(Msg::Error(format!("scan error: {}: {err}", path.display())))?;
                    continue;
                }
            };
            let path = entry.path.as_path();
            if is_excluded(&excludes, &src.original(path)) {
                continue;
            }
            // Whoever names such a place as a source wants it.
            if !entry.is_root && borders.foreign.contains_key(path) {
                wake(path, &mut borders, &excludes, shared)?;
                if borders.foreign.contains_key(path) {
                    // A source of its own brings its real metadata.
                    if entry.kind.is_dir() && !named.contains(path) {
                        skipped.push(mount_point(path));
                    }
                    continue;
                }
            }
            if entry.is_dir() && (entry.is_root || !borders.one_file_system || device_of(path) == device) {
                if let Err(err) = walker.enter(path) {
                    if !entry.is_root && was_deleted(path, entry.device, &err) {
                        continue;
                    }
                    shared.send(Msg::Error(format!("scan error: {}: {err}", path.display())))?;
                }
            }
            let (rel, raw_path) = repo_path(&src.original(path));
            if dumps.contains(&rel) {
                shared.send(Msg::Error(format!("{}: a database or image has the same path", path.display())))?;
                continue;
            }
            if !seen.insert(rel.clone()) {
                continue; // overlapping sources
            }
            let md = match entry.metadata() {
                Ok(m) => m,
                Err(err) if !entry.is_root && was_deleted(path, entry.device, &err) => continue,
                Err(err) => {
                    shared.send(Msg::Error(format!("{}: {err}", path.display())))?;
                    continue;
                }
            };
            let (mtime, mtime_nsec) = mtime_of(&md);
            let (uid, gid) = owner_of(&md);
            let mut node = Node {
                path: rel,
                kind: NodeKind::File,
                size: 0,
                mode: mode_of(&md),
                mtime,
                mtime_nsec,
                uid,
                gid,
                ctime_ns: None,
                chunks: Vec::new(),
                chunk_sizes: Vec::new(),
                link_target: None,
                raw_path,
                raw_link: None,
                same_file: None,
                placeholder: false,
                xattrs: read_xattrs(path),
            };
            let ft = md.file_type();
            if ft.is_dir() {
                node.kind = NodeKind::Dir;
                shared.send(Msg::Node { node, unchanged: false, scrambled: false })?;
            } else if ft.is_symlink() {
                node.kind = NodeKind::Symlink;
                match std::fs::read_link(path) {
                    Ok(target) => {
                        let (text, raw) = encode_name(target.as_os_str());
                        node.link_target = Some(text);
                        node.raw_link = raw;
                    }
                    Err(err) if was_deleted(path, entry.device, &err) => continue,
                    Err(err) => {
                        shared.send(Msg::Error(format!("{}: {err}", path.display())))?;
                        continue;
                    }
                }
                shared.send(Msg::Node { node, unchanged: false, scrambled: false })?;
            } else if ft.is_file() {
                node.size = md.len();
                node.ctime_ns = ctime_of(&md);
                node.same_file = same_file(&md);
                if let Some(prev) = parent.get(&node.path) {
                    if prev.same_metadata(&node) && prev.chunks.iter().all(|c| shared.have_chunk(c)) {
                        node.chunks = prev.chunks.clone();
                        shared.send(Msg::Node { node, unchanged: true, scrambled: false })?;
                        continue;
                    }
                }
                work.send((path.to_path_buf(), node, device_in(&md)))
                    .map_err(|_| anyhow!("backup aborted"))?;
            }
            // Sockets, FIFOs and device nodes are skipped.
        }
        for node in skipped {
            if seen.insert(node.path.clone()) {
                shared.send(Msg::Node { node, unchanged: false, scrambled: false })?;
            }
        }
    }
    Ok(())
}

/// Store a file's chunks; returns their ids and the number of bytes read.
fn chunk_file(path: &Path, shared: &Shared) -> Result<Chunks> {
    chunk_reader(std::fs::File::open(path)?, shared)
}

#[derive(Default)]
struct Chunks {
    ids: Vec<String>,
    sizes: Vec<u32>,
    size: u64,
    /// It begins like encrypted data.
    scrambled: bool,
}

fn chunk_reader(input: impl std::io::Read, shared: &Shared) -> Result<Chunks> {
    let params = &shared.chunker;
    let cdc = fastcdc::v2020::StreamCDC::new(input, params.min, params.avg, params.max);
    let mut out = Chunks::default();
    for chunk in cdc {
        let chunk = chunk.map_err(|e| anyhow!("read error: {e}"))?;
        if out.sizes.is_empty() {
            out.scrambled = crate::alarm::looks_random(&chunk.data);
        }
        out.size += chunk.length as u64;
        out.sizes.push(chunk.length as u32);
        let id = shared.keys.chunk_id(&chunk.data);
        let is_new =
            !shared.known.contains(&id) && shared.uploaded.lock().unwrap().insert(id.clone());
        if is_new {
            let sealed = shared.keys.seal(&chunk.data)?;
            shared.send(Msg::Upload {
                id: id.clone(),
                raw_len: chunk.length as u64,
                sealed,
            })?;
        }
        out.ids.push(id);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_file_is_no_problem_but_a_lost_disk_is() {
        let tmp = tempfile::tempdir().unwrap();
        let device = device_of(tmp.path());
        let open = |p: &Path| std::fs::File::open(p).unwrap_err();
        let file = tmp.path().join("session");
        assert!(was_deleted(&file, device, &open(&file)));
        assert!(!was_deleted(&file, device, &std::io::ErrorKind::PermissionDenied.into()));
        #[cfg(unix)]
        assert!(!was_deleted(&file, device.map(|d| d + 1), &open(&file)), "something else is mounted now");
        let deeper = tmp.path().join("gone/file");
        assert!(!was_deleted(&deeper, device, &open(&deeper)));

        // The same for files that are gone when their turn comes.
        let (tx, mut rx) = mpsc::channel(8);
        let shared = Shared { keys: Keys::generate(false), chunker: ChunkerParams::default(), known: Default::default(), uploaded: Default::default(), tx };
        let (work, queue) = std_mpsc::channel();
        for path in [&file, &deeper] {
            work.send((path.clone(), mount_point(path), device)).unwrap();
        }
        drop(work);
        chunk_worker(Arc::new(Mutex::new(queue)), Arc::new(shared)).unwrap();
        assert!(matches!(rx.blocking_recv(), Some(Msg::Error(e)) if e.contains(&deeper.display().to_string())));
        assert!(rx.blocking_recv().is_none());
    }

    #[test]
    fn windows_paths() {
        for (path, expected) in [
            (r"C:\Users\anna\a.txt", "C/Users/anna/a.txt"),
            (r"\\?\d:\data", "D/data"),
            (r"C:\", "C"),
            (r"\\?\UNC\nas\share\x", "nas/share/x"),
            (r"\\nas\share", "nas/share"),
        ] {
            assert_eq!(windows_repo_path(path), expected);
        }
    }
}

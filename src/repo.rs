//! Repository layout and object access.
//!
//! ```text
//! config                     repository metadata (plain JSON, keys are sealed)
//! data/<id[..2]>/<id>        content-addressed, deduplicated chunks
//! trees/<snapshot-id>        file listing of a snapshot
//! snapshots/<snapshot-id>    snapshot header
//! locks/<lock-id>            locks held by running operations
//! ```

use crate::crypto::{random_bytes, EncryptionInfo, Keys};
use crate::model::{Snapshot, Tree};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use futures::{StreamExt, TryStreamExt};
use opendal::{ErrorKind, Operator, Scheme};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tracing::{info, warn};

const REPO_VERSION: u32 = 1;
const CONFIG_PATH: &str = "config";
/// A lock that has not been refreshed for this long belongs to a dead process.
const LOCK_EXPIRY_HOURS: i64 = 24;
const LOCK_REFRESH: StdDuration = StdDuration::from_secs(10 * 60);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChunkerParams {
    pub min: u32,
    pub avg: u32,
    pub max: u32,
}

impl Default for ChunkerParams {
    fn default() -> Self {
        Self {
            min: 512 * 1024,
            avg: 1024 * 1024,
            max: 8 * 1024 * 1024,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RepoMeta {
    pub version: u32,
    pub id: String,
    pub created: DateTime<Utc>,
    pub chunker: ChunkerParams,
    /// Present for encrypted repositories.
    pub encryption: Option<EncryptionInfo>,
    /// Present for unencrypted repositories.
    pub id_key: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Lock {
    pub id: String,
    pub exclusive: bool,
    pub hostname: String,
    pub pid: u32,
    /// Last refresh; long operations renew it so their lock does not expire.
    pub time: DateTime<Utc>,
    pub operation: String,
    /// Identifies the running system (and container) in which `pid` is meaningful.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_scope: Option<String>,
}

impl Lock {
    fn new(exclusive: bool, operation: &str) -> Lock {
        Lock {
            id: new_id(),
            exclusive,
            hostname: hostname(),
            pid: std::process::id(),
            time: Utc::now(),
            operation: operation.into(),
            pid_scope: pid_scope(),
        }
    }

    pub fn is_stale(&self) -> bool {
        Utc::now() - self.time > Duration::hours(LOCK_EXPIRY_HOURS) || self.owner_is_dead()
    }

    /// True only when the owner ran on this very system and is certainly gone.
    fn owner_is_dead(&self) -> bool {
        self.pid_scope.is_some() && self.pid_scope == pid_scope() && !process_exists(self.pid)
    }

    fn conflicts_with(&self, exclusive: bool) -> bool {
        (exclusive || self.exclusive) && !self.is_stale()
    }
}

/// Boot id plus PID namespace: a process id can only be checked within the same scope.
#[cfg(target_os = "linux")]
fn pid_scope() -> Option<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let ns = std::fs::read_link("/proc/self/ns/pid").ok()?;
    Some(format!("{}/{}", boot.trim(), ns.display()))
}

#[cfg(windows)]
fn pid_scope() -> Option<String> {
    crate::windows::machine_id()
}

/// A new id each time the Mac starts.
#[cfg(target_os = "macos")]
fn pid_scope() -> Option<String> {
    let mut id = [0u8; 64];
    let mut len = id.len();
    // SAFETY: the name is a C string, and at most `len` bytes are written to `id`.
    let rc = unsafe { libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), id.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    let text = std::str::from_utf8(id.get(..len)?).ok()?.trim_end_matches('\0');
    (rc == 0 && !text.is_empty()).then(|| text.to_string())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn pid_scope() -> Option<String> {
    None
}

#[cfg(unix)]
pub(crate) fn process_exists(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return true };
    // SAFETY: signal 0 only checks for existence; nothing is delivered.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
pub(crate) use crate::windows::process_exists;

/// A held repository lock, renewed in the background until released.
/// Release it with [`Repo::unlock`].
pub struct LockGuard {
    pub lock: Lock,
    lost: Arc<AtomicBool>,
    /// When the lock was last written, in seconds since 1970.
    renewed: Arc<AtomicI64>,
    refresher: tokio::task::JoinHandle<()>,
}

impl LockGuard {
    /// Whether the lock still counts, as far as this process knows. Others ignore an exclusive lock that
    /// has expired, and may leave it where it is: that it still exists says nothing. An expired shared
    /// lock is removed by whoever ignores it.
    pub fn is_held(&self) -> bool {
        !self.lost.load(Ordering::SeqCst) && !(self.lock.exclusive && expired(self.renewed.load(Ordering::SeqCst)))
    }
}

/// An hour early, as the clocks of two computers differ.
fn expired(renewed: i64) -> bool {
    Utc::now().timestamp() - renewed > (LOCK_EXPIRY_HOURS - 1) * 3600
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        self.refresher.abort();
    }
}

/// Why a chunk could not be used.
#[derive(Debug)]
pub enum ChunkError {
    /// The object could not be downloaded; it may be fine.
    Unavailable(anyhow::Error),
    /// The object was downloaded and its content is wrong.
    Corrupted(anyhow::Error),
}

pub struct Repo {
    pub name: String,
    pub op: Operator,
    pub keys: Keys,
    pub meta: RepoMeta,
    pub concurrency: usize,
    /// How long to wait for a conflicting lock before giving up.
    pub lock_wait: StdDuration,
    upload_pacer: Option<Pacer>,
}

/// Spreads uploads over time to stay below a rate.
struct Pacer {
    bytes_per_sec: f64,
    next: tokio::sync::Mutex<tokio::time::Instant>,
}

impl Pacer {
    async fn wait(&self, bytes: usize) {
        let start = {
            let mut next = self.next.lock().await;
            let start = (*next).max(tokio::time::Instant::now());
            *next = start + StdDuration::from_secs_f64(bytes as f64 / self.bytes_per_sec);
            start
        };
        tokio::time::sleep_until(start).await;
    }
}

pub fn hostname() -> String {
    gethostname::gethostname().to_string_lossy().into_owned()
}

fn new_id() -> String {
    hex::encode(random_bytes::<16>())
}

fn file_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

impl Repo {
    /// Create a new repository. `password: None` creates an unencrypted repository.
    pub async fn init(
        name: &str,
        op: Operator,
        password: Option<&str>,
        concurrency: usize,
    ) -> Result<Repo> {
        if password.is_some_and(str::is_empty) {
            bail!("the repository password is empty; use --no-encryption for an unencrypted repository");
        }
        if op.exists(CONFIG_PATH).await? {
            bail!("repository '{name}' is already initialized");
        }
        let keys = Keys::generate(password.is_some());
        let meta = RepoMeta {
            version: REPO_VERSION,
            id: new_id(),
            created: Utc::now(),
            chunker: ChunkerParams::default(),
            encryption: match password {
                Some(pw) => Some(keys.seal_with_password(pw)?),
                None => None,
            },
            id_key: (!keys.is_encrypted()).then(|| keys.id_key_hex()),
        };
        for dir in ["data/", "trees/", "snapshots/", "locks/"] {
            op.create_dir(dir).await?;
        }
        crate::storage::put(&op, CONFIG_PATH, serde_json::to_vec_pretty(&meta)?)
            .await
            .context("writing repository config")?;
        Ok(Repo {
            name: name.into(),
            op,
            keys,
            meta,
            concurrency: concurrency.max(1),
            lock_wait: StdDuration::ZERO,
            upload_pacer: None,
        })
    }

    /// Read the repository metadata without unlocking it.
    pub async fn read_meta(op: &Operator) -> Result<RepoMeta> {
        let raw = match op.read(CONFIG_PATH).await {
            Ok(b) => b.to_vec(),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                bail!("no repository found here (run `cbr init` first)")
            }
            Err(e) => return Err(e.into()),
        };
        let meta: RepoMeta = serde_json::from_slice(&raw).context("parsing repository config")?;
        if meta.version != REPO_VERSION {
            bail!("unsupported repository version {}", meta.version);
        }
        Ok(meta)
    }

    pub async fn open(
        name: &str,
        op: Operator,
        password: Option<&str>,
        concurrency: usize,
    ) -> Result<Repo> {
        let meta = Self::read_meta(&op).await?;
        Self::open_with(name, op, meta, password, concurrency)
    }

    /// Unlock a repository with metadata from elsewhere, e.g. a recovery kit.
    pub fn open_with(
        name: &str,
        op: Operator,
        meta: RepoMeta,
        password: Option<&str>,
        concurrency: usize,
    ) -> Result<Repo> {
        let keys = match (&meta.encryption, &meta.id_key) {
            (Some(info), _) => {
                let pw = password.ok_or_else(|| anyhow!("repository '{name}' needs a password"))?;
                Keys::unseal(info, pw)?
            }
            (None, Some(id_key)) => Keys::plain(id_key)?,
            (None, None) => bail!("repository config has no keys"),
        };
        Ok(Repo {
            name: name.into(),
            op,
            keys,
            meta,
            concurrency: concurrency.max(1),
            lock_wait: StdDuration::ZERO,
            upload_pacer: None,
        })
    }

    pub async fn change_password(&mut self, new_password: &str) -> Result<()> {
        if !self.keys.is_encrypted() {
            bail!("repository is not encrypted");
        }
        if new_password.is_empty() {
            bail!("the new password is empty");
        }
        self.meta.encryption = Some(self.keys.seal_with_password(new_password)?);
        self.save_meta().await
    }

    /// Write the repository metadata, which includes the sealed keys.
    pub async fn save_meta(&self) -> Result<()> {
        self.write_object(CONFIG_PATH, serde_json::to_vec_pretty(&self.meta)?).await?;
        Ok(())
    }

    /// A handle for removing locks, which works without the password.
    pub async fn open_locks_only(name: &str, op: Operator) -> Result<Repo> {
        Ok(Repo {
            name: name.into(),
            meta: Self::read_meta(&op).await?,
            op,
            keys: Keys::generate(false),
            concurrency: 1,
            lock_wait: StdDuration::ZERO,
            upload_pacer: None,
        })
    }

    /// Limit the average upload rate. `None` or 0 means no limit.
    pub fn limit_uploads(&mut self, kib_per_sec: Option<u64>) {
        self.upload_pacer = kib_per_sec.filter(|k| *k > 0).map(|k| Pacer {
            bytes_per_sec: k as f64 * 1024.0,
            next: tokio::sync::Mutex::new(tokio::time::Instant::now()),
        });
    }

    /// Write an object so that it appears complete or not at all. Object stores work that
    /// way, and so do local repositories (see `storage`). SFTP and WebDAV servers may keep
    /// part of a file when the connection breaks, so there we upload first, then rename.
    async fn write_object(&self, path: &str, data: Vec<u8>) -> opendal::Result<()> {
        if !matches!(self.op.info().scheme(), Scheme::Sftp | Scheme::Webdav) {
            return crate::storage::put(&self.op, path, data).await;
        }
        let tmp = format!("{}/{}", crate::storage::TMP_DIR, new_id());
        let res = async {
            self.op.write(&tmp, data).await?;
            self.op.rename(&tmp, path).await
        }
        .await;
        match res {
            // A rename that succeeded without us getting the answer fails when repeated.
            Err(e) if e.kind() == ErrorKind::NotFound && path != CONFIG_PATH => {
                if self.op.exists(path).await? { Ok(()) } else { Err(e) }
            }
            Err(e) => {
                let _ = self.op.delete(&tmp).await;
                Err(e)
            }
            Ok(()) => Ok(()),
        }
    }

    async fn list_files(&self, prefix: &str) -> Result<Vec<String>> {
        match self.op.list_with(prefix).recursive(true).await {
            Ok(entries) => Ok(entries
                .into_iter()
                .filter(|e| e.metadata().mode().is_file())
                .map(|e| e.path().to_string())
                .collect()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    // ---- chunks ----------------------------------------------------------

    fn chunk_path(id: &str) -> String {
        format!("data/{}/{}", &id[..2], id)
    }

    /// Ids of every chunk stored in the repository.
    pub async fn list_chunks(&self) -> Result<HashSet<String>> {
        Ok(self
            .list_files("data/")
            .await?
            .iter()
            .map(|p| file_name(p).to_string())
            .filter(|n| n.len() == 64)
            .collect())
    }

    /// Number of stored chunks and their total size on the backend.
    pub async fn data_usage(&self) -> Result<(usize, u64)> {
        let entries = match self.op.list_with("data/").recursive(true).await {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => return Err(e.into()),
        };
        let files: Vec<_> = entries
            .into_iter()
            .filter(|e| e.metadata().mode().is_file())
            .collect();
        let count = files.len();
        let sizes: Vec<u64> = futures::stream::iter(files)
            .map(|e| async move {
                let len = e.metadata().content_length();
                if len > 0 {
                    return Ok::<u64, anyhow::Error>(len);
                }
                // Some backends do not report sizes when listing.
                Ok(self.op.stat(e.path()).await?.content_length())
            })
            .buffer_unordered(self.concurrency * 4)
            .try_collect()
            .await?;
        Ok((count, sizes.iter().sum()))
    }

    pub async fn put_chunk(&self, id: &str, sealed: Vec<u8>) -> Result<()> {
        if let Some(pacer) = &self.upload_pacer {
            pacer.wait(sealed.len()).await;
        }
        self.write_object(&Self::chunk_path(id), sealed)
            .await
            .with_context(|| format!("uploading chunk {id}"))?;
        Ok(())
    }

    /// Download, decrypt and verify a chunk.
    pub async fn get_chunk(&self, id: &str) -> Result<Vec<u8>> {
        self.verify_chunk(id).await.map_err(|e| match e {
            ChunkError::Unavailable(e) | ChunkError::Corrupted(e) => e,
        })
    }

    /// Like [`Repo::get_chunk`], but tells corruption apart from a failed download.
    pub async fn verify_chunk(&self, id: &str) -> std::result::Result<Vec<u8>, ChunkError> {
        let blob = self
            .op
            .read(&Self::chunk_path(id))
            .await
            .with_context(|| format!("downloading chunk {id}"))
            .map_err(ChunkError::Unavailable)?
            .to_vec();
        let data = self
            .keys
            .open(&blob)
            .with_context(|| format!("chunk {id}"))
            .map_err(ChunkError::Corrupted)?;
        if self.keys.chunk_id(&data) != id {
            return Err(ChunkError::Corrupted(anyhow!("chunk {id} is corrupted (hash mismatch)")));
        }
        Ok(data)
    }

    /// Stops when the lock is lost: then a new backup may count on these chunks.
    pub async fn delete_chunks(&self, ids: Vec<String>, lock: &LockGuard) -> Result<()> {
        futures::stream::iter(ids)
            .map(|id| async move {
                if !lock.is_held() {
                    bail!("the lock on repository '{}' was lost while deleting; please run again", self.name);
                }
                match self.op.delete(&Self::chunk_path(&id)).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(anyhow::Error::from(e)),
                }
            })
            .buffer_unordered(self.concurrency)
            .try_collect::<()>()
            .await
    }

    /// Remove half-written files of crashed processes (local repositories only).
    /// Only call this while holding an exclusive lock.
    pub async fn clean_temporary_files(&self) {
        let dir = format!("{}/", crate::storage::TMP_DIR);
        for path in self.list_files(&dir).await.unwrap_or_default() {
            if let Err(e) = self.op.delete(&path).await {
                warn!("could not remove {path}: {e}");
            }
        }
    }

    // ---- snapshots -------------------------------------------------------

    pub fn new_snapshot_id() -> String {
        hex::encode(random_bytes::<16>())
    }

    async fn put_object<T: Serialize>(&self, path: &str, value: &T) -> Result<()> {
        let sealed = self.keys.seal(&serde_json::to_vec(value)?)?;
        self.write_object(path, sealed).await?;
        Ok(())
    }

    async fn get_object<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let blob = self
            .op
            .read(path)
            .await
            .with_context(|| format!("reading {path}"))?
            .to_vec();
        self.decode_object(path, &blob)
    }

    fn decode_object<T: for<'de> Deserialize<'de>>(&self, path: &str, blob: &[u8]) -> Result<T> {
        let plain = self.keys.open(blob).with_context(|| path.to_string())?;
        serde_json::from_slice(&plain).with_context(|| format!("parsing {path}"))
    }

    /// Store a snapshot. The tree is written first so a snapshot never points at nothing.
    pub async fn save_snapshot(&self, snapshot: &Snapshot, tree: &Tree) -> Result<()> {
        self.put_object(&format!("trees/{}", snapshot.id), tree)
            .await?;
        self.save_header(snapshot).await
    }

    async fn save_header(&self, snapshot: &Snapshot) -> Result<()> {
        self.put_object(&format!("snapshots/{}", snapshot.id), snapshot).await
    }

    /// The files are fine after all: let retention delete old snapshots again. Returns whether
    /// there was an alarm.
    pub async fn clear_alarm(&self, snapshot: &Snapshot) -> Result<bool> {
        if snapshot.alarm.is_none() {
            return Ok(false);
        }
        self.save_header(&Snapshot { alarm: None, ..snapshot.clone() }).await?;
        Ok(true)
    }

    pub async fn load_tree(&self, snapshot_id: &str) -> Result<Tree> {
        self.get_object(&format!("trees/{snapshot_id}")).await
    }

    pub async fn snapshot_ids(&self) -> Result<Vec<String>> {
        Ok(self
            .list_files("snapshots/")
            .await?
            .iter()
            .map(|p| file_name(p).to_string())
            .collect())
    }

    /// All readable snapshots, oldest first. Damaged headers are skipped with a warning,
    /// so one bad object does not stop new backups or restores of other snapshots.
    pub async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        let (snaps, damaged) = self.load_snapshots().await?;
        for id in damaged {
            warn!("skipping damaged snapshot {id} in '{}' (see `cbr check`)", self.name);
        }
        Ok(snaps)
    }

    /// Readable snapshots (oldest first) and the ids of those with a damaged header.
    pub async fn load_snapshots(&self) -> Result<(Vec<Snapshot>, Vec<String>)> {
        let ids = self.snapshot_ids().await?;
        let results: Vec<(String, Option<Result<Snapshot>>)> = futures::stream::iter(ids)
            .map(|id| async move {
                let path = format!("snapshots/{id}");
                match self.op.read(&path).await {
                    Ok(b) => {
                        let parsed = self.decode_object::<Snapshot>(&path, &b.to_vec());
                        Ok((id, Some(parsed)))
                    }
                    // Deleted by someone else since it was listed.
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok((id, None)),
                    Err(e) => Err(anyhow::Error::from(e).context(format!("reading {path}"))),
                }
            })
            .buffer_unordered(self.concurrency)
            .try_collect()
            .await?;
        let mut snaps = Vec::new();
        let mut damaged = Vec::new();
        for (id, r) in results {
            match r {
                Some(Ok(s)) => snaps.push(s),
                Some(Err(_)) => damaged.push(id),
                None => {}
            }
        }
        snaps.sort_by_key(|s| s.time);
        damaged.sort();
        Ok((snaps, damaged))
    }

    pub async fn has_snapshot(&self, id: &str) -> Result<bool> {
        Ok(self.op.exists(&format!("snapshots/{id}")).await?)
    }

    /// Full id of the one snapshot starting with `prefix`, readable or not.
    pub async fn resolve_snapshot_id(&self, prefix: &str) -> Result<String> {
        let mut ids = self.snapshot_ids().await?;
        ids.retain(|id| id.starts_with(prefix));
        match ids.as_slice() {
            _ if prefix.is_empty() => bail!("empty snapshot id"),
            [one] => Ok(one.clone()),
            [] => bail!("no snapshot matches '{prefix}'"),
            _ => bail!("'{prefix}' is ambiguous; use more characters"),
        }
    }

    /// Ids of stored trees, including ones left behind without a snapshot.
    pub async fn tree_ids(&self) -> Result<Vec<String>> {
        Ok(self
            .list_files("trees/")
            .await?
            .iter()
            .map(|p| file_name(p).to_string())
            .collect())
    }

    pub async fn delete_tree(&self, id: &str) -> Result<()> {
        self.op.delete(&format!("trees/{id}")).await?;
        Ok(())
    }

    /// Find a snapshot by id prefix, or `latest` (optionally restricted to a job).
    pub async fn find_snapshot(&self, spec: &str, job: Option<&str>) -> Result<Snapshot> {
        self.find_snapshot_of(spec, job, None).await
    }

    /// The same, optionally restricted to backups of one computer.
    pub async fn find_snapshot_of(&self, spec: &str, job: Option<&str>, host: Option<&str>) -> Result<Snapshot> {
        let snaps = self.list_snapshots().await?;
        let candidates: Vec<&Snapshot> = snaps
            .iter()
            .filter(|s| job.is_none_or(|j| s.job == j) && host.is_none_or(|h| s.hostname == h))
            .collect();
        if spec == "latest" {
            return candidates
                .last()
                .map(|s| (*s).clone())
                .ok_or_else(|| anyhow!("repository has no matching snapshots"));
        }
        let matches: Vec<&&Snapshot> = candidates.iter().filter(|s| s.id.starts_with(spec)).collect();
        match matches.as_slice() {
            [one] => Ok((**one).clone()),
            [] => bail!("no snapshot matches '{spec}'"),
            _ => bail!("'{spec}' is ambiguous; use more characters"),
        }
    }

    pub async fn delete_snapshot(&self, id: &str) -> Result<()> {
        // Header first: a dangling tree is harmless, a dangling header is not.
        self.op.delete(&format!("snapshots/{id}")).await?;
        self.op.delete(&format!("trees/{id}")).await?;
        Ok(())
    }

    // ---- locks -----------------------------------------------------------

    pub async fn list_locks(&self) -> Result<Vec<Lock>> {
        let mut locks = Vec::new();
        for path in self.list_files("locks/").await? {
            match self.op.read(&path).await {
                Ok(b) => {
                    if let Ok(lock) = serde_json::from_slice::<Lock>(&b.to_vec()) {
                        locks.push(lock);
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(locks)
    }

    /// Take a lock. Shared locks (backup, copy) conflict with exclusive ones (prune).
    /// Waits up to `lock_wait` for conflicting operations to finish.
    pub async fn lock(&self, exclusive: bool, operation: &str) -> Result<LockGuard> {
        let deadline = tokio::time::Instant::now() + self.lock_wait;
        let mut announced = false;
        loop {
            let holder = match self.try_lock(exclusive, operation).await? {
                Ok(guard) => return Ok(guard),
                Err(holder) => holder,
            };
            let now = tokio::time::Instant::now();
            if now >= deadline {
                bail!(
                    "repository '{}' is locked by '{}' on {} (pid {}) since {}; \
                     if that process is gone run `cbr unlock --all --repo {}`",
                    self.name,
                    holder.operation,
                    holder.hostname,
                    holder.pid,
                    holder.time,
                    self.name
                );
            }
            if !announced {
                announced = true;
                info!(
                    "waiting for '{}' on {} to release repository '{}'",
                    holder.operation, holder.hostname, self.name
                );
            }
            // Random delay, so that two waiting processes do not keep colliding.
            let pause = StdDuration::from_millis(1000 + u64::from(random_bytes::<1>()[0]) * 8);
            tokio::time::sleep(pause.min(deadline - now)).await;
        }
    }

    /// One attempt: announce the lock first, then look for conflicts. Checking before
    /// writing would let two processes both see an unlocked repository.
    async fn try_lock(
        &self,
        exclusive: bool,
        operation: &str,
    ) -> Result<std::result::Result<LockGuard, Lock>> {
        let find_conflict = |locks: Vec<Lock>, own: &str| {
            locks.into_iter().find(|l| l.id != own && l.conflicts_with(exclusive))
        };
        if let Some(holder) = find_conflict(self.list_locks().await?, "") {
            return Ok(Err(holder));
        }
        let lock = Lock::new(exclusive, operation);
        let path = format!("locks/{}", lock.id);
        crate::storage::put(&self.op, &path, serde_json::to_vec(&lock)?).await?;
        let locks = match self.list_locks().await {
            Ok(l) => l,
            Err(e) => {
                let _ = self.op.delete(&path).await;
                return Err(e);
            }
        };
        if exclusive {
            // Remove expired locks we are about to ignore. If such an owner is alive after
            // all (e.g. a laptop waking up), it notices and does not save its snapshot.
            for l in locks.iter().filter(|l| l.id != lock.id && l.is_stale()) {
                warn!("removing stale lock of '{}' on {} (pid {})", l.operation, l.hostname, l.pid);
                self.op.delete(&format!("locks/{}", l.id)).await?;
            }
        }
        if let Some(holder) = find_conflict(locks, &lock.id) {
            self.op.delete(&path).await?;
            return Ok(Err(holder));
        }

        let lost = Arc::new(AtomicBool::new(false));
        let renewed = Arc::new(AtomicI64::new(lock.time.timestamp()));
        let refresher = tokio::spawn(refresh_lock(self.op.clone(), lock.clone(), lost.clone(), renewed.clone()));
        Ok(Ok(LockGuard { lock, lost, renewed, refresher }))
    }

    /// Fail if the lock was removed while we worked: a prune may have deleted data.
    pub async fn ensure_locked(&self, guard: &LockGuard) -> Result<()> {
        let path = format!("locks/{}", guard.lock.id);
        if !guard.is_held() || !self.op.exists(&path).await? {
            bail!("the lock on repository '{}' was lost while working; please run again", self.name);
        }
        Ok(())
    }

    pub async fn unlock(&self, guard: LockGuard) -> Result<()> {
        // Stop the refresher completely first, or it could write the lock back.
        guard.refresher.abort();
        while !guard.refresher.is_finished() {
            tokio::time::sleep(StdDuration::from_millis(1)).await;
        }
        self.op.delete(&format!("locks/{}", guard.lock.id)).await?;
        Ok(())
    }

    /// Remove locks. With `all = false` only stale locks are removed.
    pub async fn remove_locks(&self, all: bool) -> Result<usize> {
        let mut n = 0;
        for lock in self.list_locks().await? {
            if all || lock.is_stale() {
                self.op.delete(&format!("locks/{}", lock.id)).await?;
                n += 1;
            }
        }
        Ok(n)
    }
}

async fn refresh_lock(op: Operator, mut lock: Lock, lost: Arc<AtomicBool>, renewed: Arc<AtomicI64>) {
    let path = format!("locks/{}", lock.id);
    loop {
        tokio::time::sleep(LOCK_REFRESH).await;
        if lock.exclusive && expired(renewed.load(Ordering::SeqCst)) {
            // This computer slept. To renew the lock now would hide that others worked meanwhile.
            warn!("the lock for '{}' has expired", lock.operation);
            lost.store(true, Ordering::SeqCst);
            return;
        }
        match op.exists(&path).await {
            Ok(true) => {}
            Ok(false) => {
                warn!("the lock for '{}' was removed by another process", lock.operation);
                lost.store(true, Ordering::SeqCst);
                return;
            }
            Err(e) => {
                warn!("could not check the repository lock: {e}");
                continue;
            }
        }
        lock.time = Utc::now();
        let Ok(body) = serde_json::to_vec(&lock) else { return };
        match crate::storage::put(&op, &path, body).await {
            Ok(()) => renewed.store(lock.time.timestamp(), Ordering::SeqCst),
            Err(e) => warn!("could not refresh the repository lock: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn memory_repo() -> Repo {
        let op = Operator::new(opendal::services::Memory::default()).unwrap().finish();
        Repo::init("mem", op, None, 2).await.unwrap()
    }

    async fn plant(repo: &Repo, lock: &Lock) {
        let body = serde_json::to_vec(lock).unwrap();
        repo.op.write(&format!("locks/{}", lock.id), body).await.unwrap();
    }

    #[tokio::test]
    async fn shared_and_exclusive_locks() {
        let repo = memory_repo().await;
        let a = repo.lock(false, "backup").await.unwrap();
        let b = repo.lock(false, "copy").await.unwrap();
        assert!(repo.lock(true, "prune").await.is_err());
        // a failed attempt leaves nothing behind
        assert_eq!(repo.list_locks().await.unwrap().len(), 2);
        repo.unlock(a).await.unwrap();
        repo.unlock(b).await.unwrap();
        let x = repo.lock(true, "prune").await.unwrap();
        assert!(repo.lock(false, "backup").await.is_err());
        repo.unlock(x).await.unwrap();
        assert!(repo.list_locks().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn waits_for_a_conflicting_lock() {
        let mut repo = memory_repo().await;
        repo.lock_wait = StdDuration::from_secs(20);
        let held = repo.lock(true, "prune").await.unwrap();
        let (got, _) = tokio::join!(repo.lock(false, "backup"), async {
            tokio::time::sleep(StdDuration::from_millis(200)).await;
            repo.unlock(held).await.unwrap();
        });
        repo.unlock(got.unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn expired_lock_is_taken_over_and_its_owner_notices() {
        let repo = memory_repo().await;
        let slow = repo.lock(false, "backup").await.unwrap();
        repo.ensure_locked(&slow).await.unwrap();
        let mut expired = slow.lock.clone();
        expired.time = Utc::now() - Duration::hours(LOCK_EXPIRY_HOURS + 1);
        plant(&repo, &expired).await;
        let prune = repo.lock(true, "prune").await.unwrap();
        assert!(repo.ensure_locked(&slow).await.is_err());
        repo.unlock(prune).await.unwrap();
    }

    #[tokio::test]
    async fn prune_notices_that_it_slept_too_long() {
        let repo = memory_repo().await;
        let id = "ab".repeat(32);
        repo.put_chunk(&id, vec![1]).await.unwrap();
        let (prune, old) = (repo.lock(true, "prune").await.unwrap(), Utc::now() - Duration::hours(LOCK_EXPIRY_HOURS + 1));
        prune.renewed.store(old.timestamp(), Ordering::SeqCst);
        plant(&repo, &Lock { time: old, ..prune.lock.clone() }).await;
        // A backup ignores the lock, but leaves it there.
        let backup = repo.lock(false, "backup").await.unwrap();
        assert_eq!(repo.list_locks().await.unwrap().len(), 2);
        assert!(repo.ensure_locked(&prune).await.is_err());
        assert!(repo.delete_chunks(vec![id], &prune).await.is_err());
        assert_eq!(repo.list_chunks().await.unwrap().len(), 1);
        repo.ensure_locked(&backup).await.unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn lock_of_a_dead_process_is_ignored() {
        let repo = memory_repo().await;
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let mut lock = Lock::new(true, "prune");
        lock.pid = child.id();
        plant(&repo, &lock).await;
        let l = repo.lock(false, "backup").await.unwrap();
        repo.unlock(l).await.unwrap();
        // the same pid on another system says nothing
        lock.pid_scope = Some("other".into());
        plant(&repo, &lock).await;
        assert!(repo.lock(false, "backup").await.is_err());
    }

    #[tokio::test]
    async fn damaged_header_does_not_hide_other_snapshots() {
        let repo = memory_repo().await;
        repo.op.write("snapshots/bad", "garbage").await.unwrap();
        let (good, damaged) = repo.load_snapshots().await.unwrap();
        assert!(good.is_empty());
        assert_eq!(damaged, ["bad"]);
        assert_eq!(repo.resolve_snapshot_id("ba").await.unwrap(), "bad");
    }

    #[tokio::test]
    async fn uploads_can_be_paced() {
        let mut repo = memory_repo().await;
        repo.limit_uploads(Some(100));
        let started = std::time::Instant::now();
        for i in 0..4u8 {
            repo.put_chunk(&hex::encode([i; 32]), vec![i; 10 * 1024]).await.unwrap();
        }
        // the first upload starts at once, three more follow 0.1 s apart
        let took = started.elapsed().as_secs_f64();
        assert!((0.25..2.0).contains(&took), "{took}");
    }

    #[tokio::test]
    async fn empty_password_is_refused() {
        let op = Operator::new(opendal::services::Memory::default()).unwrap().finish();
        assert!(Repo::init("mem", op, Some(""), 2).await.is_err());
    }
}

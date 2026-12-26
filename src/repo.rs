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
use opendal::{ErrorKind, Operator};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const REPO_VERSION: u32 = 1;
const CONFIG_PATH: &str = "config";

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
    pub time: DateTime<Utc>,
    pub operation: String,
}

impl Lock {
    pub fn is_stale(&self) -> bool {
        Utc::now() - self.time > Duration::hours(24)
    }
}

pub struct Repo {
    pub name: String,
    pub op: Operator,
    pub keys: Keys,
    pub meta: RepoMeta,
    pub concurrency: usize,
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
        op.write(CONFIG_PATH, serde_json::to_vec_pretty(&meta)?)
            .await
            .context("writing repository config")?;
        Ok(Repo {
            name: name.into(),
            op,
            keys,
            meta,
            concurrency: concurrency.max(1),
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
        })
    }

    pub async fn change_password(&mut self, new_password: &str) -> Result<()> {
        if !self.keys.is_encrypted() {
            bail!("repository is not encrypted");
        }
        self.meta.encryption = Some(self.keys.seal_with_password(new_password)?);
        self.op
            .write(CONFIG_PATH, serde_json::to_vec_pretty(&self.meta)?)
            .await?;
        Ok(())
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
        self.op
            .write(&Self::chunk_path(id), sealed)
            .await
            .with_context(|| format!("uploading chunk {id}"))?;
        Ok(())
    }

    /// Download, decrypt and verify a chunk.
    pub async fn get_chunk(&self, id: &str) -> Result<Vec<u8>> {
        let blob = self
            .op
            .read(&Self::chunk_path(id))
            .await
            .with_context(|| format!("downloading chunk {id}"))?
            .to_vec();
        let data = self
            .keys
            .open(&blob)
            .with_context(|| format!("chunk {id}"))?;
        if self.keys.chunk_id(&data) != id {
            bail!("chunk {id} is corrupted (hash mismatch)");
        }
        Ok(data)
    }

    pub async fn delete_chunks(&self, ids: Vec<String>) -> Result<()> {
        futures::stream::iter(ids)
            .map(|id| async move {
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

    // ---- snapshots -------------------------------------------------------

    pub fn new_snapshot_id() -> String {
        hex::encode(random_bytes::<16>())
    }

    async fn put_object<T: Serialize>(&self, path: &str, value: &T) -> Result<()> {
        let sealed = self.keys.seal(&serde_json::to_vec(value)?)?;
        self.op.write(path, sealed).await?;
        Ok(())
    }

    async fn get_object<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let blob = self
            .op
            .read(path)
            .await
            .with_context(|| format!("reading {path}"))?
            .to_vec();
        let plain = self.keys.open(&blob).with_context(|| path.to_string())?;
        serde_json::from_slice(&plain).with_context(|| format!("parsing {path}"))
    }

    /// Store a snapshot. The tree is written first so a snapshot never points at nothing.
    pub async fn save_snapshot(&self, snapshot: &Snapshot, tree: &Tree) -> Result<()> {
        self.put_object(&format!("trees/{}", snapshot.id), tree)
            .await?;
        self.put_object(&format!("snapshots/{}", snapshot.id), snapshot)
            .await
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

    /// All snapshots, oldest first.
    pub async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        let ids = self.snapshot_ids().await?;
        let mut snaps: Vec<Snapshot> = futures::stream::iter(ids)
            .map(|id| async move { self.get_object::<Snapshot>(&format!("snapshots/{id}")).await })
            .buffer_unordered(self.concurrency)
            .try_collect()
            .await?;
        snaps.sort_by_key(|s| s.time);
        Ok(snaps)
    }

    /// Find a snapshot by id prefix, or `latest` (optionally restricted to a job).
    pub async fn find_snapshot(&self, spec: &str, job: Option<&str>) -> Result<Snapshot> {
        let snaps = self.list_snapshots().await?;
        let candidates: Vec<&Snapshot> = snaps
            .iter()
            .filter(|s| job.is_none_or(|j| s.job == j))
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
    pub async fn lock(&self, exclusive: bool, operation: &str) -> Result<Lock> {
        for other in self.list_locks().await? {
            if other.is_stale() {
                continue;
            }
            if exclusive || other.exclusive {
                bail!(
                    "repository '{}' is locked by '{}' on {} (pid {}) since {}; \
                     if that process is gone run `cbr unlock --repo {}`",
                    self.name,
                    other.operation,
                    other.hostname,
                    other.pid,
                    other.time,
                    self.name
                );
            }
        }
        let lock = Lock {
            id: new_id(),
            exclusive,
            hostname: hostname(),
            pid: std::process::id(),
            time: Utc::now(),
            operation: operation.into(),
        };
        self.op
            .write(&format!("locks/{}", lock.id), serde_json::to_vec(&lock)?)
            .await?;
        Ok(lock)
    }

    pub async fn unlock(&self, lock: &Lock) -> Result<()> {
        self.op.delete(&format!("locks/{}", lock.id)).await?;
        Ok(())
    }

    /// Remove locks. With `all = false` only stale locks are removed.
    pub async fn remove_locks(&self, all: bool) -> Result<usize> {
        let mut n = 0;
        for lock in self.list_locks().await? {
            if all || lock.is_stale() {
                self.unlock(&lock).await?;
                n += 1;
            }
        }
        Ok(n)
    }
}

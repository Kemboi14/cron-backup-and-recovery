//! Repository maintenance: forget (retention), prune (garbage collection), check (verify).

use crate::config::Retention;
use crate::repo::{ChunkError, LockGuard, Repo};
use crate::retention::{self, Decision};
use anyhow::Result;
use futures::{StreamExt, TryStreamExt};
use rand::seq::SliceRandom;
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};

/// Apply a retention policy, deleting snapshot headers + trees (data is removed by prune).
pub async fn forget(
    repo: &Repo,
    policy: &Retention,
    job: Option<&str>,
    dry_run: bool,
) -> Result<Vec<Decision>> {
    let snaps: Vec<_> = repo
        .list_snapshots()
        .await?
        .into_iter()
        // Log backups depend on each other: only SAP HANA itself may decide to delete them.
        .filter(|s| job.map_or(!s.job.starts_with(crate::backint::JOB_PREFIX), |j| s.job == j))
        .collect();
    let decisions = retention::apply(&snaps, policy);
    if !dry_run {
        let doomed: Vec<String> =
            decisions.iter().filter(|d| !d.keep).map(|d| d.snapshot.id.clone()).collect();
        forget_ids(repo, &doomed).await?;
    }
    Ok(decisions)
}

/// Delete specific snapshots, given by their full ids.
pub async fn forget_ids(repo: &Repo, ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let lock = repo.lock(false, "forget").await?;
    let res: Result<()> = async {
        for id in ids {
            info!("forgetting snapshot {id}");
            repo.delete_snapshot(id).await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = repo.unlock(lock).await {
        warn!("could not remove lock: {e:#}");
    }
    res
}

/// Chunk ids referenced by every snapshot.
pub async fn referenced_chunks(repo: &Repo) -> Result<HashSet<String>> {
    let ids = repo.snapshot_ids().await?;
    let mut trees = futures::stream::iter(ids)
        .map(|id| async move { repo.load_tree(&id).await })
        .buffer_unordered(repo.concurrency);
    // One listing after the other: all of them together may not fit into memory.
    let mut out = HashSet::new();
    while let Some(tree) = trees.try_next().await? {
        out.extend(tree.nodes.into_iter().flat_map(|n| n.chunks));
    }
    Ok(out)
}

#[derive(Debug, Default)]
pub struct PruneReport {
    pub total_chunks: usize,
    pub referenced_chunks: usize,
    pub removed_chunks: usize,
    /// File listings left behind by interrupted operations.
    pub removed_trees: usize,
}

/// Delete data no snapshot refers to. Takes an exclusive lock.
pub async fn prune(repo: &Repo, dry_run: bool) -> Result<PruneReport> {
    let lock = repo.lock(true, "prune").await?;
    let res = prune_inner(repo, dry_run, &lock).await;
    if let Err(e) = repo.unlock(lock).await {
        warn!("could not remove lock: {e:#}");
    }
    res
}

/// Chunks deleted before prune looks again whether the repository is still its own.
const DELETE_AT_ONCE: usize = 1000;

async fn prune_inner(repo: &Repo, dry_run: bool, lock: &LockGuard) -> Result<PruneReport> {
    let live: HashSet<String> = repo.snapshot_ids().await?.into_iter().collect();
    let orphans: Vec<String> =
        repo.tree_ids().await?.into_iter().filter(|t| !live.contains(t)).collect();
    let referenced = referenced_chunks(repo).await?;
    let all = repo.list_chunks().await?;
    let unused: Vec<String> = all.difference(&referenced).cloned().collect();
    let report = PruneReport {
        total_chunks: all.len(),
        referenced_chunks: referenced.len(),
        removed_chunks: unused.len(),
        removed_trees: orphans.len(),
    };
    if !dry_run {
        // After a long sleep of this computer the lock may be gone, and a new backup may use these.
        for some in unused.chunks(DELETE_AT_ONCE) {
            repo.ensure_locked(lock).await?;
            repo.delete_chunks(some.to_vec(), lock).await?;
        }
        repo.ensure_locked(lock).await?;
        for id in &orphans {
            repo.delete_tree(id).await?;
        }
        repo.clean_temporary_files().await;
    }
    Ok(report)
}

#[derive(Debug, Default)]
pub struct CheckReport {
    pub snapshots: usize,
    pub referenced_chunks: usize,
    pub stored_chunks: usize,
    /// (snapshot short id, chunk id)
    pub missing: Vec<(String, String)>,
    /// Chunks whose content is wrong.
    pub damaged: Vec<String>,
    /// Chunks that could not be downloaded; they may be fine.
    pub unreadable: Vec<String>,
    /// Snapshots whose header or file listing cannot be read.
    pub broken_snapshots: Vec<String>,
    pub chunks_read: usize,
    /// Damaged chunks deleted so that the next backup uploads them again.
    pub removed_chunks: usize,
}

impl CheckReport {
    pub fn ok(&self) -> bool {
        self.missing.is_empty()
            && self.damaged.is_empty()
            && self.unreadable.is_empty()
            && self.broken_snapshots.is_empty()
    }
}

/// Verify repository integrity. With `read_data` every referenced chunk is downloaded
/// and its hash verified (a full "SureBackup"-style verification).
pub async fn check(repo: &Repo, read_data: bool) -> Result<CheckReport> {
    check_with(repo, if read_data { 100 } else { 0 }, false).await
}

/// Like [`check`]. `repair` also deletes damaged chunks: as long as a damaged chunk is
/// stored, new backups count on it. Once it is gone, the next backup of a file that still
/// has this content uploads it again, which also heals older snapshots.
///
/// Without `repair`, `percent` of the data is verified, picked at random each time.
pub async fn check_with(repo: &Repo, percent: u8, repair: bool) -> Result<CheckReport> {
    if !repair {
        // Keeps a prune from deleting data while we look for it.
        let lock = match repo.lock(false, "check").await {
            Ok(l) => Some(l),
            Err(e) if e.is::<opendal::Error>() => {
                warn!("checking without a lock, as the repository is not writable: {e:#}");
                None
            }
            Err(e) => return Err(e),
        };
        let res = check_inner(repo, percent).await;
        if let Some(lock) = lock {
            if let Err(e) = repo.unlock(lock).await {
                warn!("could not remove lock: {e:#}");
            }
        }
        return res;
    }
    let lock = repo.lock(true, "repair").await?;
    let res = async {
        let mut report = check_inner(repo, 100).await?;
        repo.ensure_locked(&lock).await?;
        repo.delete_chunks(report.damaged.clone(), &lock).await?;
        report.removed_chunks = report.damaged.len();
        Ok(report)
    }
    .await;
    if let Err(e) = repo.unlock(lock).await {
        warn!("could not remove lock: {e:#}");
    }
    res
}

async fn check_inner(repo: &Repo, percent: u8) -> Result<CheckReport> {
    // Snapshots first: chunks of a backup finishing meanwhile must not look missing.
    let (snaps, damaged_headers) = repo.load_snapshots().await?;
    // The snapshots that need each chunk. The listings themselves may not fit into memory together.
    let mut needed: HashMap<String, Vec<usize>> = HashMap::new();
    let mut report = CheckReport {
        snapshots: snaps.len() + damaged_headers.len(),
        broken_snapshots: damaged_headers,
        ..Default::default()
    };
    for (i, s) in snaps.iter().enumerate() {
        match repo.load_tree(&s.id).await {
            Ok(tree) => {
                for c in tree.nodes.into_iter().flat_map(|n| n.chunks) {
                    let users = needed.entry(c).or_default();
                    if users.last() != Some(&i) {
                        users.push(i);
                    }
                }
            }
            // Removed by a retention run since we listed it.
            Err(_) if !repo.has_snapshot(&s.id).await? => report.snapshots -= 1,
            Err(e) => {
                warn!("{e:#}");
                report.broken_snapshots.push(s.id.clone());
            }
        }
    }
    let stored = repo.list_chunks().await?;
    report.stored_chunks = stored.len();
    report.referenced_chunks = needed.len();
    for (c, users) in needed.iter().filter(|(c, _)| !stored.contains(*c)) {
        report.missing.extend(users.iter().map(|i| (snaps[*i].short_id().to_string(), c.clone())));
    }
    report.missing.sort();
    if percent > 0 {
        let mut to_read: Vec<String> =
            needed.into_keys().filter(|c| stored.contains(c)).collect();
        if percent < 100 {
            to_read.shuffle(&mut rand::thread_rng());
            to_read.truncate((to_read.len() * usize::from(percent)).div_ceil(100));
        }
        report.chunks_read = to_read.len();
        let mut results = futures::stream::iter(to_read)
            .map(|id| async move { (repo.verify_chunk(&id).await.map(|_| ()), id) })
            .buffer_unordered(repo.concurrency);
        while let Some((res, id)) = results.next().await {
            match res {
                Ok(()) => {}
                Err(ChunkError::Corrupted(e)) => {
                    warn!("{e:#}");
                    report.damaged.push(id);
                }
                Err(ChunkError::Unavailable(e)) => {
                    warn!("{e:#}");
                    report.unreadable.push(id);
                }
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prune_deletes_nothing_without_its_lock() {
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap().finish();
        let repo = Repo::init("mem", op, None, 2).await.unwrap();
        repo.put_chunk(&"ab".repeat(32), vec![1]).await.unwrap();
        let lock = repo.lock(true, "prune").await.unwrap();
        // As another computer does when it takes this one for dead.
        repo.remove_locks(true).await.unwrap();
        assert!(prune_inner(&repo, false, &lock).await.is_err());
        assert_eq!(repo.list_chunks().await.unwrap().len(), 1);
        drop(lock);
        assert_eq!(prune(&repo, false).await.unwrap().removed_chunks, 1);
        assert!(repo.list_chunks().await.unwrap().is_empty());
    }
}

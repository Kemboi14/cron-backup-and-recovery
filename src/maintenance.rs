//! Repository maintenance: forget (retention), prune (garbage collection), check (verify).

use crate::config::Retention;
use crate::repo::Repo;
use crate::retention::{self, Decision};
use anyhow::Result;
use futures::{StreamExt, TryStreamExt};
use std::collections::HashSet;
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
        .filter(|s| job.is_none_or(|j| s.job == j))
        .collect();
    let decisions = retention::apply(&snaps, policy);
    if !dry_run {
        let doomed: Vec<_> = decisions.iter().filter(|d| !d.keep).collect();
        if !doomed.is_empty() {
            let lock = repo.lock(false, "forget").await?;
            let res: Result<()> = async {
                for d in doomed {
                    info!("forgetting snapshot {} ({})", d.snapshot.short_id(), d.snapshot.time);
                    repo.delete_snapshot(&d.snapshot.id).await?;
                }
                Ok(())
            }
            .await;
            repo.unlock(&lock).await?;
            res?;
        }
    }
    Ok(decisions)
}

/// Chunk ids referenced by every snapshot.
pub async fn referenced_chunks(repo: &Repo) -> Result<HashSet<String>> {
    let ids = repo.snapshot_ids().await?;
    let trees: Vec<_> = futures::stream::iter(ids)
        .map(|id| async move { repo.load_tree(&id).await })
        .buffer_unordered(repo.concurrency)
        .try_collect()
        .await?;
    Ok(trees
        .into_iter()
        .flat_map(|t| t.nodes.into_iter().flat_map(|n| n.chunks))
        .collect())
}

#[derive(Debug, Default)]
pub struct PruneReport {
    pub total_chunks: usize,
    pub referenced_chunks: usize,
    pub removed_chunks: usize,
}

/// Delete data no snapshot refers to. Takes an exclusive lock.
pub async fn prune(repo: &Repo, dry_run: bool) -> Result<PruneReport> {
    let lock = repo.lock(true, "prune").await?;
    let res = prune_inner(repo, dry_run).await;
    if let Err(e) = repo.unlock(&lock).await {
        warn!("could not remove lock: {e:#}");
    }
    res
}

async fn prune_inner(repo: &Repo, dry_run: bool) -> Result<PruneReport> {
    let referenced = referenced_chunks(repo).await?;
    let all = repo.list_chunks().await?;
    let unused: Vec<String> = all.difference(&referenced).cloned().collect();
    let report = PruneReport {
        total_chunks: all.len(),
        referenced_chunks: referenced.len(),
        removed_chunks: unused.len(),
    };
    if !dry_run && !unused.is_empty() {
        repo.delete_chunks(unused).await?;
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
    /// Chunks that failed to download, decrypt or verify.
    pub damaged: Vec<String>,
    pub chunks_read: usize,
}

impl CheckReport {
    pub fn ok(&self) -> bool {
        self.missing.is_empty() && self.damaged.is_empty()
    }
}

/// Verify repository integrity. With `read_data` every referenced chunk is downloaded
/// and its hash verified (a full "SureBackup"-style verification).
pub async fn check(repo: &Repo, read_data: bool) -> Result<CheckReport> {
    let mut report = CheckReport::default();
    let stored = repo.list_chunks().await?;
    report.stored_chunks = stored.len();
    let snaps = repo.list_snapshots().await?;
    report.snapshots = snaps.len();
    let mut referenced = HashSet::new();
    for s in &snaps {
        let tree = repo.load_tree(&s.id).await?;
        for n in tree.nodes {
            for c in n.chunks {
                if !stored.contains(&c) {
                    report.missing.push((s.short_id().to_string(), c.clone()));
                }
                referenced.insert(c);
            }
        }
    }
    report.referenced_chunks = referenced.len();
    if read_data {
        let to_read: Vec<String> = referenced.into_iter().filter(|c| stored.contains(c)).collect();
        report.chunks_read = to_read.len();
        let damaged: Vec<String> = futures::stream::iter(to_read)
            .map(|id| async move {
                match repo.get_chunk(&id).await {
                    Ok(_) => None,
                    Err(e) => {
                        warn!("{e:#}");
                        Some(id)
                    }
                }
            })
            .buffer_unordered(repo.concurrency)
            .filter_map(|x| async move { x })
            .collect()
            .await;
        report.damaged = damaged;
    }
    Ok(report)
}

//! Backup copy: replicate snapshots to a second repository (3-2-1 rule).
//!
//! Chunks are decrypted with the source keys, re-addressed and re-encrypted with the
//! destination keys, so the two repositories can have different passwords and backends.

use crate::repo::Repo;
use anyhow::Result;
use futures::{StreamExt, TryStreamExt};
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};

/// Copy snapshots missing from `dst`. Returns the ids of the copied snapshots.
pub async fn copy(src: &Repo, dst: &Repo, job: Option<&str>) -> Result<Vec<String>> {
    let src_lock = src.lock(false, "copy (source)").await?;
    let dst_lock = match dst.lock(false, "copy").await {
        Ok(l) => l,
        Err(e) => {
            let _ = src.unlock(src_lock).await;
            return Err(e);
        }
    };

    let result: Result<Vec<String>> = async {
        let existing: HashSet<String> = dst.snapshot_ids().await?.into_iter().collect();
        let todo: Vec<_> = src
            .list_snapshots()
            .await?
            .into_iter()
            .filter(|s| job.is_none_or(|j| s.job == j))
            .filter(|s| !existing.contains(&s.id))
            .collect();
        if todo.is_empty() {
            return Ok(Vec::new());
        }
        let mut dst_known = dst.list_chunks().await?;
        let mut mapping = seed_mapping(src, dst, &existing, job).await;
        // Never rely on a chunk the destination has lost; copy it again instead.
        mapping.retain(|_, d| dst_known.contains(d));
        let mut copied = Vec::new();
        for snap in todo {
            let mut tree = src.load_tree(&snap.id).await?;
            let needed: HashSet<String> = tree
                .nodes
                .iter()
                .flat_map(|n| n.chunks.iter())
                .filter(|c| !mapping.contains_key(*c))
                .cloned()
                .collect();
            let known = &dst_known;
            let results: Vec<(String, String, bool)> = futures::stream::iter(needed)
                .map(|sid| async move {
                    let data = src.get_chunk(&sid).await?;
                    let did = dst.keys.chunk_id(&data);
                    let upload = !known.contains(&did);
                    if upload {
                        dst.put_chunk(&did, dst.keys.seal(&data)?).await?;
                    }
                    Ok::<_, anyhow::Error>((sid, did, upload))
                })
                .buffer_unordered(src.concurrency)
                .try_collect()
                .await?;
            let uploaded = results.iter().filter(|r| r.2).count();
            for (s, d, _) in results {
                dst_known.insert(d.clone());
                mapping.insert(s, d);
            }
            for node in tree.nodes.iter_mut() {
                for c in node.chunks.iter_mut() {
                    *c = mapping[c.as_str()].clone();
                }
            }
            dst.ensure_locked(&dst_lock).await?;
            dst.save_snapshot(&snap, &tree).await?;
            info!(
                "copied snapshot {} to '{}' ({} new chunks uploaded)",
                snap.short_id(),
                dst.name,
                uploaded
            );
            copied.push(snap.id);
        }
        Ok(copied)
    }
    .await;

    for (repo, lock) in [(dst, dst_lock), (src, src_lock)] {
        if let Err(e) = repo.unlock(lock).await {
            warn!("could not remove lock on '{}': {e:#}", repo.name);
        }
    }
    result
}

/// Pre-compute source->destination chunk ids from the newest snapshot both
/// repositories already hold: chunk lists of the same path line up one to one.
/// This avoids downloading unchanged data again on every incremental copy.
async fn seed_mapping(
    src: &Repo,
    dst: &Repo,
    in_dst: &HashSet<String>,
    job: Option<&str>,
) -> HashMap<String, String> {
    let mut mapping = HashMap::new();
    let Ok(snaps) = src.list_snapshots().await else { return mapping };
    let Some(common) = snaps
        .iter()
        .rev()
        .find(|s| in_dst.contains(&s.id) && job.is_none_or(|j| s.job == j))
    else {
        return mapping;
    };
    let (Ok(a), Ok(b)) = (src.load_tree(&common.id).await, dst.load_tree(&common.id).await) else {
        return mapping;
    };
    let dst_nodes: HashMap<&str, &Vec<String>> =
        b.nodes.iter().map(|n| (n.path.as_str(), &n.chunks)).collect();
    for n in &a.nodes {
        if let Some(d) = dst_nodes.get(n.path.as_str()) {
            if d.len() == n.chunks.len() {
                for (s, d) in n.chunks.iter().zip(d.iter()) {
                    mapping.insert(s.clone(), d.clone());
                }
            }
        }
    }
    mapping
}

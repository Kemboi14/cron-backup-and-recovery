//! Bring back a repository whose files were deleted or overwritten in a bucket that keeps old
//! versions, for example one with Object Lock after an attack.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use opendal::{ErrorKind, Operator};
use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub struct Report {
    pub looked_at: usize,
    /// Files put back, or that would be.
    pub restored: Vec<String>,
}

struct Version {
    time: DateTime<Utc>,
    id: String,
    size: u64,
}

/// Put back the newest version of every missing file. With `before`, also replace files that
/// were changed after that moment by their version from then. Old versions are only read.
pub async fn undelete(op: &Operator, before: Option<DateTime<Utc>>, dry_run: bool) -> Result<Report> {
    if !op.info().full_capability().list_with_versions {
        bail!("this storage has no old versions to go back to. For an S3 bucket with versioning or object lock, set enable_versioning = \"true\" in the options of the repository");
    }
    let mut report = Report::default();
    let mut wanted = Vec::new();
    // Locks are left out: they only matter to programs that are running.
    for prefix in ["config", "data/", "trees/", "snapshots/"] {
        let mut old: BTreeMap<String, Version> = BTreeMap::new();
        let mut current: BTreeMap<String, String> = BTreeMap::new();
        let mut entries = op.lister_with(prefix).recursive(true).versions(true).await.context("listing the old versions")?;
        while let Some(entry) = entries.try_next().await? {
            let m = entry.metadata();
            if !m.mode().is_file() || entry.path().ends_with('/') || m.is_deleted() || (prefix == "config" && entry.path() != "config") {
                continue;
            }
            let (Some(id), Some(time)) = (m.version(), m.last_modified()) else { continue };
            if m.is_current() == Some(true) {
                current.insert(entry.path().into(), id.into());
            }
            if before.is_none_or(|b| time <= b) && old.get(entry.path()).is_none_or(|v| v.time < time) {
                old.insert(entry.path().into(), Version { time, id: id.into(), size: m.content_length() });
            }
        }
        report.looked_at += old.len();
        wanted.extend(old.into_iter().filter(|(path, v)| match current.get(path) {
            Some(id) => before.is_some() && *id != v.id,
            None => true,
        }));
    }
    if !dry_run {
        futures::stream::iter(wanted.iter().map(Ok::<_, anyhow::Error>))
            .try_for_each_concurrent(8, |(path, v)| async move {
                let data = op.read_with(path).version(&v.id).await.with_context(|| format!("reading the old version of {path}"))?;
                if data.len() as u64 != v.size {
                    bail!("the old version of {path} has the wrong size");
                }
                op.write(path, data).await.with_context(|| format!("putting back {path}"))?;
                Ok(())
            })
            .await?;
        match op.stat("config").await {
            Err(e) if e.kind() == ErrorKind::NotFound => bail!("no version of a cbr repository was found here"),
            other => other?,
        };
    }
    report.restored = wanted.into_iter().map(|(p, _)| p).collect();
    Ok(report)
}

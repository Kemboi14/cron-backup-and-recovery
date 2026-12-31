//! Restore drills: restore the newest backup of a job into a private scratch folder, prove
//! that every file arrived intact, look inside the database dumps, and delete it all again.

use crate::config::{Config, JobConfig};
use crate::database::{self, DumpState};
use crate::model::Snapshot;
use crate::repo::Repo;
use crate::restore::{restore, selection, RestoreOptions};
use crate::scheduler::{finish_run, run_hook, JobLock, JobProgress, JobRun, Status};
use anyhow::{bail, Context, Result};
use chrono::{Local, Utc};
use humansize::{format_size, BINARY};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, warn};

/// Runs named `drill:JOB` test the restore of a job instead of making a backup.
pub const DRILL_PREFIX: &str = "drill:";
/// Never fill the disk of a working server completely.
const SPARE_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct DrillOptions {
    /// Restore from this repository instead of the job's own, e.g. the offsite copy.
    pub from: Option<String>,
    /// Leave the restored files in place.
    pub keep: bool,
}

/// "3 hours", "1 day": enough detail to judge the age of a backup.
pub fn span(secs: i64) -> String {
    let (n, unit) = match secs.max(0) {
        s if s < 90 => (s, "second"),
        s if s < 90 * 60 => (s / 60, "minute"),
        s if s < 48 * 3600 => (s / 3600, "hour"),
        s => (s / 86400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

fn base_dir(config: &Config) -> PathBuf {
    config.general.drill_dir.clone().unwrap_or_else(|| config.general.state_dir.join("drill"))
}

fn scratch_dir(config: &Config, job: &str) -> PathBuf {
    base_dir(config).join(format!("cbr-drill-{}", crate::scheduler::file_safe(job)))
}

/// Restored files; removed when dropped, also after an error.
struct Scratch {
    path: PathBuf,
    keep: bool,
}

impl Scratch {
    fn create(path: PathBuf, keep: bool) -> Result<Scratch> {
        remove(&path).with_context(|| format!("removing the old {}", path.display()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok(Scratch { path, keep })
    }

    fn finish(mut self) -> Result<()> {
        if self.keep {
            return Ok(());
        }
        self.keep = true; // one attempt is enough
        remove(&self.path).with_context(|| {
            format!("the restored files could not be deleted; remove {} yourself", self.path.display())
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.keep {
            if let Err(e) = remove(&self.path) {
                warn!("cannot delete {}: {e}", self.path.display());
            }
        }
    }
}

/// Delete a folder of restored files, including folders restored without write permission.
fn remove(dir: &Path) -> std::io::Result<()> {
    fn unlock(dir: &Path) {
        #[cfg(unix)]
        let _ = std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => unlock(&entry.path()), // never through a symlink
                #[cfg(windows)]
                Ok(t) if t.is_file() => crate::windows::make_writable(&entry.path()),
                _ => {}
            }
        }
    }
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(md) if md.is_dir() => {}
        Ok(_) => return Err(std::io::Error::other("not a folder")),
    }
    unlock(dir);
    std::fs::remove_dir_all(dir)
}

/// Remove what drills left behind when cbr was killed.
pub fn remove_leftovers(config: &Config) {
    for job in config.jobs.keys() {
        let dir = scratch_dir(config, job);
        if dir.exists() {
            if let Ok(Some(_lock)) = JobLock::acquire(config, &format!("{DRILL_PREFIX}{job}")) {
                match remove(&dir) {
                    Ok(()) => tracing::info!("removed the files of an interrupted restore drill of '{job}'"),
                    Err(e) => warn!("cannot delete {}: {e}", dir.display()),
                }
            }
        }
    }
}

/// Free space for the current user, or `None` if the system does not say.
pub(crate) fn free_space(dir: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: `path` is a valid C string and `st` is written by the call before use.
        unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            #[allow(clippy::unnecessary_cast)] // the types differ between systems
            (libc::statvfs(path.as_ptr(), &mut st) == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
        }
    }
    #[cfg(windows)]
    {
        crate::windows::free_space(dir)
    }
}

/// Run a drill and record it like a job. `None`: a drill of this job is already running.
pub async fn run(config: &Config, name: &str, opts: &DrillOptions, progress: &JobProgress) -> Option<JobRun> {
    let mut run = JobRun::new(config, &format!("{DRILL_PREFIX}{name}"));
    let _lock = match JobLock::acquire(config, &run.job) {
        Ok(Some(lock)) => lock,
        Ok(None) => return None,
        Err(e) => {
            // Two drills would delete each other's files.
            run.status = Status::Failed;
            run.messages.push(format!("cannot use the state folder: {e}"));
            return Some(run);
        }
    };
    progress.enter("drill");
    if let Err(e) = drill(config, name, opts, &mut run).await {
        error!("restore drill of '{name}' failed: {e:#}");
        run.status = Status::Failed;
        run.messages.insert(0, format!("{e:#}"));
    }
    run.finished = Utc::now();
    finish_run(config, &run).await;
    Some(run)
}

/// The newest snapshot of the job, preferably from this computer.
async fn newest(repo: &Repo, job: &str) -> Result<Snapshot> {
    let host = crate::repo::hostname();
    let mut snaps: Vec<_> = repo.list_snapshots().await?.into_iter().filter(|s| s.job == job).collect();
    if snaps.iter().any(|s| s.hostname == host) {
        snaps.retain(|s| s.hostname == host);
    }
    snaps
        .into_iter()
        .max_by_key(|s| s.time)
        .with_context(|| format!("there is no backup of '{job}' in repository '{}'", repo.name))
}

async fn drill(config: &Config, name: &str, opts: &DrillOptions, run: &mut JobRun) -> Result<()> {
    let job = config.job(name)?;
    let source = opts.from.as_ref().or(job.drill_repository.as_ref()).unwrap_or(&job.repository);
    run.repository = source.clone();
    let repo = Arc::new(crate::open_repo(config, source, false).await?);
    // Keeps a prune from deleting the data while it is being restored.
    let guard = repo.lock(false, "restore drill").await?;
    let result = drill_locked(config, name, job, opts, &repo, run).await;
    if let Err(e) = repo.unlock(guard).await {
        warn!("cannot release the lock on '{source}': {e:#}");
    }
    result
}

async fn drill_locked(
    config: &Config,
    name: &str,
    job: &JobConfig,
    opts: &DrillOptions,
    repo: &Arc<Repo>,
    run: &mut JobRun,
) -> Result<()> {
    let snap = newest(repo, name).await?;
    run.snapshot = Some(snap.id.clone());
    if job.boot_test.iter().any(|t| t.only) {
        return boot_tests(config, name, job, repo, &snap, run).await;
    }
    restore_test(config, name, job, opts, repo, &snap, run).await?;
    boot_tests(config, name, job, repo, &snap, run).await
}

/// Where the pictures of the last boot tests of a job are.
pub fn pictures(config: &Config, job: &str) -> PathBuf {
    config.general.state_dir.join("boot-tests").join(crate::scheduler::file_safe(job))
}

/// Start the machines in the backup and see whether they come up, one after the other.
async fn boot_tests(config: &Config, name: &str, job: &JobConfig, repo: &Arc<Repo>, snap: &Snapshot, run: &mut JobRun) -> Result<()> {
    if job.boot_test.is_empty() {
        return Ok(());
    }
    let tree = repo.load_tree(&snap.id).await?;
    let machines: Vec<_> = crate::guest::saved(&tree).into_iter().filter(|m| m.readable).collect();
    let dir = pictures(config, name);
    let _ = std::fs::remove_dir_all(&dir);
    let (mut tested, mut failed) = (0, Vec::new());
    for m in &machines {
        let Some(test) = job.boot_test.iter().find(|t| t.covers(&m.name)).cloned() else { continue };
        tested += 1;
        let disks = match crate::guest::open_disks(repo, &tree, m).await {
            Ok(d) => d,
            Err(e) => {
                failed.push(format!("{}: {e:#}", m.name));
                continue;
            }
        };
        let title = m.name.clone();
        let (result, picture) = tokio::task::spawn_blocking(move || crate::boot::test(&title, disks, &test)).await?;
        if let Some(picture) = picture {
            let file = dir.join(format!("{}.png", crate::scheduler::file_safe(&m.name)));
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&file, picture)) {
                run.warn(format!("cannot save {}: {e}", file.display()));
            }
        }
        match result {
            Ok(seen) => run.messages.push(format!("{}: {seen}", m.name)),
            Err(e) => failed.push(format!("{}: {e:#}", m.name)),
        }
    }
    if !failed.is_empty() {
        bail!("a machine did not start from its backup: {}", failed.join("; "));
    }
    if tested == 0 {
        bail!("boot_test fits none of the machines in the backup that can be started");
    }
    Ok(())
}

async fn restore_test(
    config: &Config,
    name: &str,
    job: &JobConfig,
    opts: &DrillOptions,
    repo: &Repo,
    snap: &Snapshot,
    run: &mut JobRun,
) -> Result<()> {
    let (files, size) = selection(&repo.load_tree(&snap.id).await?, &job.drill_include)?;
    if files == 0 {
        bail!("the newest backup ({}) contains no files to restore", snap.short_id());
    }
    let dir = match opts.keep {
        true => {
            let dir = scratch_dir(config, name).with_extension("kept");
            if dir.exists() {
                bail!("{} still has the files of an earlier drill; delete it first", dir.display());
            }
            dir
        }
        false => scratch_dir(config, name),
    };
    // Kept only from when something is in it: an empty folder would be in the way next time.
    let mut scratch = Scratch::create(dir, false)?;
    if let Some(free) = free_space(&scratch.path) {
        if free < size.saturating_add(SPARE_BYTES) {
            bail!(
                "not enough space for a restore drill in {}: it needs {} and 1 GiB to spare, {} are free. \
                 Set `drill_dir` in [general] to a bigger disk, or `drill_include` for this job",
                scratch.path.display(),
                format_size(size, BINARY),
                format_size(free, BINARY)
            );
        }
    }

    scratch.keep = opts.keep;
    let started = Instant::now();
    let stats = restore(
        repo,
        &snap.id,
        &RestoreOptions {
            target: scratch.path.clone(),
            include: job.drill_include.clone(),
            overwrite: true,
            verify: true,
            ..Default::default()
        },
    )
    .await?;
    let took = started.elapsed();
    run.messages.push(format!(
        "restored and verified {} of {files} files ({}) from '{}' in {}; the backup of {} was {} old",
        stats.files,
        format_size(stats.bytes, BINARY),
        repo.name,
        if took.as_secs() == 0 { "less than a second".into() } else { span(took.as_secs() as i64) },
        snap.time.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
        span((Utc::now() - snap.time).num_seconds()),
    ));
    if stats.errors > 0 || stats.files != files {
        bail!("{} items could not be restored; the log names them", stats.errors.max(files - stats.files.min(files)));
    }
    if snap.stats.errors > 0 {
        run.warn(format!("the backup itself is incomplete: {} items could not be read", snap.stats.errors));
    }

    let mut unusable = Vec::new();
    for db in &job.databases {
        let path = scratch.path.join(db.repo_path());
        if !path.exists() {
            if job.drill_include.is_empty() {
                unusable.push(format!("{}: no dump in the backup", db.label()));
            }
            continue;
        }
        let label = db.label();
        let db = db.clone();
        match tokio::task::spawn_blocking(move || database::inspect(&db, &path)).await? {
            DumpState::Good(how) => run.messages.push(format!("{label}: {how}")),
            DumpState::Unknown(why) => run.messages.push(format!("{label}: {why}")),
            DumpState::Bad(why) => unusable.push(format!("{label}: {why}")),
        }
    }
    if !unusable.is_empty() {
        bail!("unusable database backup: {}", unusable.join("; "));
    }

    if let Some(cmd) = &job.drill_command {
        let envs = [
            ("CBR_JOB", name.to_string()),
            ("CBR_SNAPSHOT", snap.id.clone()),
            ("CBR_DRILL_DIR", scratch.path.display().to_string()),
        ];
        run_hook(cmd, &envs, job.hook_timeout_secs.map(Duration::from_secs)).await.context("drill_command failed")?;
        run.messages.push("drill_command succeeded".into());
    }
    if opts.keep {
        run.messages.push(format!("the restored files are in {}", scratch.path.display()));
    }
    if let Err(e) = scratch.finish() {
        run.warn(format!("{e:#}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans() {
        assert_eq!(span(1), "1 second");
        assert_eq!(span(3600 * 26), "26 hours");
        assert_eq!(span(86400 * 3 + 5), "3 days");
    }

    #[cfg(unix)]
    #[test]
    fn removes_locked_folders_but_nothing_behind_links() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let dir = tmp.path().join("scratch");
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::fs::write(dir.join("a/b/f"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("a/link")).unwrap();
        for d in ["a/b", "a"] {
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        remove(&dir).unwrap();
        assert!(!dir.exists() && outside.join("keep").exists());
        remove(&dir).unwrap(); // nothing there is fine
    }
}

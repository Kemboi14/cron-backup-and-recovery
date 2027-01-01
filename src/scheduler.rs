//! Job runner and cron scheduler daemon.

use crate::backup::{backup, BackupOptions, Progress};
use crate::config::{Config, JobConfig};
use crate::model::{Snapshot, SnapshotStats};
use crate::drill::{self, DrillOptions, DRILL_PREFIX};
use crate::{copy, maintenance, open_repo};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Local, Utc};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio::sync::watch;
use tracing::{error, info, warn};

/// Parse a cron expression.
///
/// * 5 fields: standard cron `min hour day-of-month month day-of-week` (0/7 = Sunday)
/// * 6 or 7 fields: `sec min hour day-of-month month day-of-week [year]` (1 = Sunday)
/// * shortcuts: `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`
pub fn parse_schedule(expr: &str) -> Result<Schedule> {
    let e = expr.trim();
    let full = if e.starts_with('@') {
        e.to_string()
    } else {
        let fields: Vec<&str> = e.split_whitespace().collect();
        match fields.len() {
            5 => format!(
                "0 {} {} {} {} {}",
                fields[0],
                fields[1],
                fields[2],
                fields[3],
                convert_dow(fields[4])?
            ),
            6 | 7 => e.to_string(),
            n => bail!("cron expression must have 5, 6 or 7 fields, found {n}"),
        }
    };
    Schedule::from_str(&full).map_err(|err| anyhow!("invalid cron expression '{expr}': {err}"))
}

/// Translate a standard-cron day-of-week field (0-7, 0 and 7 = Sunday) to the
/// 1-7 (1 = Sunday) numbering of the `cron` crate. Names pass through unchanged.
fn convert_dow(field: &str) -> Result<String> {
    let num = |s: &str| -> Result<Option<u32>> {
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
            return Ok(None);
        }
        match s.parse() {
            Ok(n) if n <= 7 => Ok(Some(n)),
            _ => bail!("day of week {s} is out of range 0-7"),
        }
    };
    let mut parts: Vec<String> = Vec::new();
    for item in field.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, s)) => (r, Some(s)),
            None => (item, None),
        };
        let bounds = match range.split_once('-') {
            Some((a, b)) => num(a)?.zip(num(b)?),
            None => num(range)?.map(|n| (n, if step.is_some() { 6.max(n) } else { n })),
        };
        let Some((from, to)) = bounds else {
            parts.push(item.to_string()); // names and `*`
            continue;
        };
        let step: usize = match step {
            Some(s) => s.parse().ok().filter(|n| *n > 0).with_context(|| format!("invalid step '{s}'"))?,
            None => 1,
        };
        if from > to {
            bail!("day of week range {range} runs backwards");
        }
        // List the days one by one, as a range may wrap around Sunday.
        for day in (from..=to).step_by(step) {
            let day = (day % 7 + 1).to_string();
            if !parts.contains(&day) {
                parts.push(day);
            }
        }
    }
    Ok(parts.join(","))
}

/// Whether a 5-field expression limits both the day of month and the weekday.
pub(crate) fn restricts_both_days(expr: &str) -> bool {
    let f: Vec<&str> = expr.split_whitespace().collect();
    f.len() == 5 && !f[2].starts_with(['*', '?']) && !f[4].starts_with(['*', '?'])
}

/// Whether a run was due between `last_started` and `now`.
pub(crate) fn missed_run(schedule: &Schedule, last_started: DateTime<Utc>, now: DateTime<Local>) -> bool {
    schedule
        .after(&last_started.with_timezone(&Local))
        .next()
        .is_some_and(|due| due < now)
}

pub fn next_run(expr: &str) -> Result<Option<DateTime<Local>>> {
    Ok(parse_schedule(expr)?.upcoming(Local).next())
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Success,
    Warning,
    Failed,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Status::Success => "success",
            Status::Warning => "warning",
            Status::Failed => "failed",
        })
    }
}

/// Runs named `check:REPOSITORY` verify a repository instead of making a backup.
pub const CHECK_PREFIX: &str = "check:";
/// Runs named `restore:...` were started from the dashboard.
pub const RESTORE_PREFIX: &str = "restore:";
/// Data verified per scheduled check unless `check_data_percent` is set.
const CHECK_DEFAULT_PERCENT: u8 = 5;

/// The outcome of one job run, stored in the history and sent to webhooks.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct JobRun {
    pub job: String,
    pub hostname: String,
    pub status: Status,
    pub started: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub repository: String,
    pub snapshot: Option<String>,
    pub stats: Option<SnapshotStats>,
    pub forgotten_snapshots: usize,
    pub pruned_chunks: usize,
    pub copied: Vec<String>,
    pub messages: Vec<String>,
    /// It failed, and the daemon tries again soon. Until then nobody is told.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub again: bool,
}

/// Whether and when a scheduled run that failed is tried again.
#[derive(Clone)]
pub struct Again {
    schedule: Schedule,
    wait: chrono::Duration,
    /// Tries left after this one.
    left: u32,
}

impl Again {
    fn new(job: &JobConfig, schedule: &Schedule) -> Again {
        let wait = chrono::Duration::minutes(job.retry_wait_minutes.unwrap_or(10).into());
        Again { schedule: schedule.clone(), wait, left: job.retries }
    }

    /// Not if the next scheduled run comes first anyway.
    fn worth_it(&self, now: DateTime<Local>) -> bool {
        self.left > 0 && self.schedule.after(&now).next().is_none_or(|next| next > now + self.wait)
    }
}

impl JobRun {
    pub(crate) fn warn(&mut self, msg: String) {
        warn!("{msg}");
        if self.status == Status::Success {
            self.status = Status::Warning;
        }
        self.messages.push(msg);
    }
}

pub(crate) async fn run_hook(cmd: &str, envs: &[(&str, String)], timeout: Option<Duration>) -> Result<()> {
    let mut command = tokio::process::Command::from(crate::database::shell_command(cmd));
    #[cfg(unix)]
    if timeout.is_some() {
        command.process_group(0); // so that everything the command started can be stopped
    }
    command.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    for (k, v) in envs {
        command.env(k, v);
    }
    let mut child = command.spawn().with_context(|| format!("running '{cmd}'"))?;
    let tail = Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let reader = child.stderr.take().map(|err| tokio::spawn(forward_stderr(err, tail.clone())));
    let status = match timeout {
        None => child.wait().await?,
        Some(limit) => match tokio::time::timeout(limit, child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                kill_group(&mut child).await;
                bail!("'{cmd}' was stopped after {} seconds", limit.as_secs());
            }
        },
    };
    if !status.success() {
        // Something started in the background may keep the pipe open: do not wait for it.
        if let Some(r) = reader {
            let _ = tokio::time::timeout(Duration::from_secs(1), r).await;
        }
        let lines: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        let detail = if lines.is_empty() { String::new() } else { format!(":\n{}", lines.join("\n")) };
        bail!("'{cmd}' exited with {status}{detail}");
    }
    Ok(())
}

/// Pass a command's error output on to our own, keeping the last lines for the job report.
async fn forward_stderr(
    err: tokio::process::ChildStderr,
    tail: Arc<std::sync::Mutex<VecDeque<String>>>,
) {
    const KEEP_LINES: usize = 5;
    const KEEP_CHARS: usize = 500;
    let mut reader = tokio::io::BufReader::new(err);
    let mut line = Vec::new();
    while matches!(reader.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
        let _ = std::io::stderr().write_all(&line);
        let text = String::from_utf8_lossy(&line);
        if !text.trim().is_empty() {
            let mut tail = tail.lock().unwrap();
            if tail.len() == KEEP_LINES {
                tail.pop_front();
            }
            tail.push_back(text.trim_end().chars().take(KEEP_CHARS).collect());
        }
        line.clear();
    }
}

async fn kill_group(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: the child leads its own process group and has not been reaped yet.
        unsafe { libc::kill(-pid, libc::SIGTERM) };
        if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_ok() {
            return;
        }
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        // Also stops what the command started.
        let _ = tokio::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
}

/// What a running job is doing right now.
#[derive(Debug, Default)]
pub struct JobProgress {
    phase: std::sync::Mutex<&'static str>,
    pub backup: Arc<Progress>,
}

impl JobProgress {
    pub fn phase(&self) -> &'static str {
        *self.phase.lock().unwrap()
    }

    pub(crate) fn enter(&self, phase: &'static str) {
        *self.phase.lock().unwrap() = phase;
    }
}

/// A job name as a file name.
pub(crate) fn file_safe(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02x}"),
        })
        .collect()
}

/// Marks a job as running for every cbr process that uses the same state directory.
/// The operating system releases the lock when the process ends, even after a crash.
pub(crate) struct JobLock {
    file: std::fs::File,
}

impl JobLock {
    /// `Ok(None)` when another process is running the job.
    pub(crate) fn acquire(config: &Config, name: &str) -> std::io::Result<Option<JobLock>> {
        let dir = config.general.state_dir.join("running");
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(file_safe(name)))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(JobLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Drop for JobLock {
    /// Closing the file is not enough: a command that is just being started has a copy of it for a
    /// moment, and the job would still seem to run.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl JobRun {
    pub(crate) fn new(config: &Config, name: &str) -> JobRun {
        JobRun {
            job: name.into(),
            hostname: crate::repo::hostname(),
            status: Status::Success,
            started: Utc::now(),
            finished: Utc::now(),
            repository: match name.strip_prefix(CHECK_PREFIX) {
                Some(repo) => repo.to_string(),
                None => config.jobs.get(job_of(name)).map(|j| j.repository.clone()).unwrap_or_default(),
            },
            snapshot: None,
            stats: None,
            forgotten_snapshots: 0,
            pruned_chunks: 0,
            copied: Vec::new(),
            messages: Vec::new(),
            again: false,
        }
    }
}

/// The configured job that a run or a drill belongs to.
fn job_of(name: &str) -> &str {
    name.strip_prefix(DRILL_PREFIX).unwrap_or(name)
}

/// Run a job end to end. Failures are part of the result; `None` means that another
/// process is already running this job.
pub async fn run_job(config: &Config, name: &str, progress: &JobProgress) -> Option<JobRun> {
    try_job(config, name, progress, None).await
}

/// Like `run_job`. After a failure that `again` allows to repeat, `JobRun::again` is set.
async fn try_job(config: &Config, name: &str, progress: &JobProgress, again: Option<&Again>) -> Option<JobRun> {
    let mut run = JobRun::new(config, name);
    let _awake = crate::awake::stay_awake();
    if name.starts_with(CHECK_PREFIX) {
        return run_check(config, run, progress).await;
    }
    if let Some(job) = name.strip_prefix(DRILL_PREFIX) {
        return drill::run(config, job, &DrillOptions::default(), progress).await;
    }
    let job = match config.job(name) {
        Ok(j) => j.clone(),
        Err(e) => {
            run.status = Status::Failed;
            run.messages.push(format!("{e:#}"));
            return Some(run);
        }
    };
    let _lock = match JobLock::acquire(config, name) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => return None,
        Err(e) => {
            warn!("cannot guard job '{name}' against running twice: {e}");
            None
        }
    };
    let hook_timeout = job.hook_timeout_secs.map(Duration::from_secs);

    if let Err(e) = run_steps(config, name, &job, &mut run, progress).await {
        error!("job '{name}' failed: {e:#}");
        run.status = Status::Failed;
        run.messages.push(format!("{e:#}"));
    }

    if let Some(cmd) = &job.post_command {
        progress.enter("post-command");
        let envs = [
            ("CBR_JOB", name.to_string()),
            ("CBR_STATUS", run.status.to_string()),
            ("CBR_SNAPSHOT", run.snapshot.clone().unwrap_or_default()),
        ];
        if let Err(e) = run_hook(cmd, &envs, hook_timeout).await {
            run.warn(format!("post_command failed: {e:#}"));
        }
    }
    if let Some(a) = again.filter(|a| run.status == Status::Failed && a.worth_it(Local::now())) {
        run.again = true;
        run.messages.push(format!("cbr tries again in {} min. Tries left: {}", a.wait.num_minutes(), a.left));
    }
    run.finished = Utc::now();
    finish_run(config, &run).await;
    Some(run)
}

/// Verify a repository as a scheduled run: result in the history, webhook and dashboard.
async fn run_check(config: &Config, mut run: JobRun, progress: &JobProgress) -> Option<JobRun> {
    let _lock = match JobLock::acquire(config, &run.job) {
        Ok(None) => return None,
        Ok(lock) => lock,
        Err(_) => None, // two checks at the same time are harmless
    };
    progress.enter("check");
    let name = run.repository.clone();
    let result = async {
        let percent = config.repository(&name)?.check_data_percent.unwrap_or(CHECK_DEFAULT_PERCENT);
        let repo = open_repo(config, &name, false).await?;
        maintenance::check_with(&repo, percent, false).await
    }
    .await;
    match result {
        Ok(rep) => {
            run.messages.push(format!(
                "{} snapshots and {} data chunks present, {} chunks downloaded and verified",
                rep.snapshots, rep.stored_chunks, rep.chunks_read
            ));
            if !rep.damaged.is_empty() || !rep.missing.is_empty() || !rep.broken_snapshots.is_empty() {
                run.status = Status::Failed;
                run.messages.insert(0, format!(
                    "repository '{name}' is damaged: {} missing chunks, {} damaged chunks, {} broken \
                     snapshots. Run `cbr check -r {name} --read-data` for details",
                    rep.missing.len(),
                    rep.damaged.len(),
                    rep.broken_snapshots.len()
                ));
            } else if !rep.unreadable.is_empty() {
                run.warn(format!("{} chunks could not be downloaded", rep.unreadable.len()));
            }
        }
        Err(e) => {
            error!("check of '{name}' failed: {e:#}");
            run.status = Status::Failed;
            run.messages.push(format!("{e:#}"));
        }
    }
    run.finished = Utc::now();
    finish_run(config, &run).await;
    Some(run)
}

/// Write a finished run to the history and tell people about it.
pub(crate) async fn finish_run(config: &Config, run: &JobRun) {
    if let Err(e) = record_history(config, run) {
        warn!("could not write job history: {e:#}");
    }
    if !run.again {
        crate::notify::finished(config, run).await;
    }
}

async fn run_steps(
    config: &Config,
    name: &str,
    job: &JobConfig,
    run: &mut JobRun,
    progress: &JobProgress,
) -> Result<()> {
    if let Some(cmd) = &job.pre_command {
        progress.enter("pre-command");
        let timeout = job.hook_timeout_secs.map(Duration::from_secs);
        run_hook(cmd, &[("CBR_JOB", name.to_string())], timeout)
            .await
            .context("pre_command failed")?;
    }
    progress.enter("backup");
    let repo = Arc::new(open_repo(config, &job.repository, false).await?);
    info!("job '{name}': backing up to '{}'", job.repository);
    let mut exclude = job.exclude.clone();
    if job.local_only {
        exclude.extend(crate::server::exclude_stores(config, job));
    }
    let snap = backup(
        &repo,
        &BackupOptions {
            job: name.into(),
            sources: job.sources.clone(),
            exclude,
            tags: job.tags.clone(),
            one_file_system: job.one_file_system,
            local_only: job.local_only,
            extras: job.extras(),
            vss: job.vss,
            watch: job.ransomware_check.unwrap_or(true),
            progress: Some(progress.backup.clone()),
        },
    )
    .await?;
    info!(
        "job '{name}': snapshot {} ({} files, {} new chunks)",
        snap.short_id(),
        snap.stats.files,
        snap.stats.new_chunks
    );
    run.snapshot = Some(snap.id.clone());
    run.stats = Some(snap.stats.clone());
    if snap.stats.errors > 0 {
        run.warn(format!("{} items could not be read", snap.stats.errors));
    }

    let problems = progress.backup.problems.lock().unwrap().clone();
    let incomplete = problems.iter().any(|p| p.incomplete);
    for p in problems {
        // Already in the log since it happened.
        run.status = Status::Warning;
        run.messages.push(p.text);
    }

    let mut suspicious = snap.alarm.is_some();
    if let Some(alarm) = &snap.alarm {
        run.warn(format!(
            "THIS LOOKS LIKE RANSOMWARE OR A SERIOUS MISTAKE: {alarm}. Look at the computer now. All older backups are kept; \
             if everything is fine, run `cbr trust {}`",
            snap.short_id()
        ));
    } else if let Some(old) = open_alarm(&repo, &snap).await? {
        suspicious = true;
        run.warn(format!(
            "the backup {} of {} looked like the work of ransomware or a mistake. Backups from before are kept until you run `cbr trust {}`",
            old.short_id(),
            old.time.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
            old.short_id()
        ));
    }

    // An unmounted disk looks like an empty folder. Do not let such snapshots push the
    // good ones out of the retention window.
    let retention = if snap.stats.files == 0 && had_files_before(&repo, &snap).await? {
        run.warn(
            "the snapshot contains no files although the previous one did; is the source \
             mounted? Old snapshots were kept"
                .into(),
        );
        None
    } else if incomplete {
        run.warn("old snapshots were kept, because this one is not complete".into());
        None
    } else {
        job.retention.as_ref()
    };

    if let Some(policy) = retention {
        progress.enter("retention");
        let (forgotten, pruned) = apply_retention(&repo, policy, name, job.prune, run).await;
        run.forgotten_snapshots += forgotten;
        run.pruned_chunks += pruned;
    }

    for target in &job.copy_to {
        progress.enter("copy");
        let result: Result<()> = async {
            let dst = open_repo(config, target, false).await?;
            let copied = copy::copy(&repo, &dst, Some(name)).await?;
            run.copied.extend(copied.snapshots.iter().map(|id| format!("{target}:{}", &id[..8])));
            if let Some(problem) = copied.problem(&job.repository) {
                run.warn(format!("copy to '{target}': {problem}"));
            }
            if let Some(policy) = retention {
                let (forgotten, pruned) = apply_retention(&dst, policy, name, job.prune, run).await;
                run.forgotten_snapshots += forgotten;
                run.pruned_chunks += pruned;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            run.warn(format!("copy to '{target}' failed: {e:#}"));
        }
    }

    if !job.replicate.is_empty() && suspicious {
        run.warn("the standby copies were left as they are, because of the alarm".into());
    } else if !job.replicate.is_empty() {
        progress.enter("replicate");
        let tree = repo.load_tree(&snap.id).await?;
        for to in &job.replicate {
            match crate::vsphere::replicate(&repo, &tree, to).await {
                Ok((done, wrong)) => {
                    run.messages.extend(done);
                    wrong.into_iter().for_each(|w| run.warn(w));
                }
                Err(e) => run.warn(format!("replication to {} failed: {e:#}", to.server)),
            }
        }
    }
    Ok(())
}

/// The newest snapshot of the series whose alarm nobody has cleared.
async fn open_alarm(repo: &crate::repo::Repo, snap: &Snapshot) -> Result<Option<Snapshot>> {
    let series = repo.list_snapshots().await?.into_iter().filter(|s| s.job == snap.job && s.hostname == snap.hostname);
    Ok(series.filter(|s| s.alarm.is_some()).max_by_key(|s| s.time))
}

/// Whether any earlier snapshot in the same series contained files.
async fn had_files_before(repo: &crate::repo::Repo, snap: &Snapshot) -> Result<bool> {
    Ok(repo.list_snapshots().await?.iter().any(|s| {
        s.id != snap.id && s.job == snap.job && s.hostname == snap.hostname && s.stats.files > 0
    }))
}

async fn apply_retention(
    repo: &crate::repo::Repo,
    policy: &crate::config::Retention,
    job: &str,
    prune: bool,
    run: &mut JobRun,
) -> (usize, usize) {
    let mut pruned = 0;
    let forgotten = match maintenance::forget(repo, policy, Some(job), false).await {
        Ok(decisions) => decisions.iter().filter(|d| !d.keep).count(),
        Err(e) => {
            run.warn(format!("retention on '{}' failed: {e:#}", repo.name));
            return (0, 0);
        }
    };
    if prune && forgotten > 0 {
        match maintenance::prune(repo, false).await {
            Ok(r) => pruned = r.removed_chunks,
            Err(e) => run.warn(format!("prune on '{}' skipped: {e:#}", repo.name)),
        }
    }
    (forgotten, pruned)
}

/// The history file is trimmed to `HISTORY_KEEP` runs when it grows beyond this size.
const HISTORY_MAX_BYTES: u64 = 8 * 1024 * 1024;
const HISTORY_KEEP: usize = 5000;

pub(crate) fn history_path(config: &Config) -> std::path::PathBuf {
    config.general.state_dir.join("history.jsonl")
}

pub(crate) fn record_history(config: &Config, run: &JobRun) -> Result<()> {
    let dir = &config.general.state_dir;
    std::fs::create_dir_all(dir)?;
    // Held until the end: several jobs or processes may finish at the same time.
    let guard = std::fs::File::create(dir.join("history.lock"))?;
    guard.lock()?;
    let path = history_path(config);
    let mut line = serde_json::to_string(run)?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new().create(true).read(true).append(true).open(&path)?;
    // A line cut short by a crash or a full disk must not swallow this one.
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut end = [0];
        file.read_exact(&mut end)?;
        if end[0] != b'\n' {
            line.insert(0, '\n');
        }
    }
    file.write_all(line.as_bytes())?;
    drop(file);
    if std::fs::metadata(&path)?.len() > HISTORY_MAX_BYTES {
        trim_history(&path, HISTORY_KEEP)?;
    }
    Ok(())
}

fn trim_history(path: &std::path::Path, keep: usize) -> Result<()> {
    let raw = std::fs::read(path)?;
    let lines: Vec<&[u8]> = raw.split_inclusive(|b| *b == b'\n').collect();
    // Also halve oversized files, or long messages could cause a rewrite after every run.
    let skip = lines.len().saturating_sub(keep).max(lines.len() / 2);
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, lines[skip..].concat())?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The last `limit` job runs, oldest first. Damaged lines are ignored.
pub fn read_history(config: &Config, limit: usize) -> Result<Vec<JobRun>> {
    let raw = match std::fs::read(history_path(config)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut runs: Vec<JobRun> = raw
        .rsplit(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice(l).ok())
        .take(limit)
        .collect();
    runs.reverse();
    Ok(runs)
}

/// A job that is running in this process.
#[derive(Clone)]
pub struct RunningJob {
    pub since: DateTime<Utc>,
    pub progress: Arc<JobProgress>,
}

/// Runs jobs while making sure the same job never runs twice at the same time.
pub struct JobRunner {
    config: watch::Sender<Arc<Config>>,
    running: std::sync::Mutex<HashMap<String, RunningJob>>,
}

struct RunningGuard<'a> {
    runner: &'a JobRunner,
    name: String,
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.runner.running.lock().unwrap().remove(&self.name);
    }
}

impl JobRunner {
    pub fn new(config: Arc<Config>) -> Arc<JobRunner> {
        Arc::new(JobRunner {
            config: watch::Sender::new(config),
            running: Default::default(),
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.config.borrow().clone()
    }

    /// Use new settings from now on. Jobs that are running finish with the old ones.
    pub fn set_config(&self, config: Config) {
        self.config.send_replace(Arc::new(config));
    }

    /// Jobs currently running, with their start time.
    pub fn running(&self) -> HashMap<String, RunningJob> {
        self.running.lock().unwrap().clone()
    }

    /// Run a job; returns `None` without doing anything if it is already running.
    pub async fn run(&self, name: &str) -> Option<JobRun> {
        let (config, job) = (self.config(), name.to_string());
        self.run_with(name, |progress| async move { run_job(&config, &job, &progress).await }).await
    }

    /// Run a job because of its schedule: if it fails, try again as often as its settings say.
    async fn run_scheduled(&self, name: &str, schedule: &Schedule, mut stop: watch::Receiver<bool>) -> Option<JobRun> {
        let config = self.config();
        let mut again = config.jobs.get(name).map(|job| Again::new(job, schedule));
        loop {
            let (settings, job, a) = (self.config(), name.to_string(), again.clone());
            let run = self.run_with(name, |progress| async move { try_job(&settings, &job, &progress, a.as_ref()).await }).await?;
            let Some(a) = again.as_mut().filter(|_| run.again) else { return Some(run) };
            info!("job '{name}': failed; trying again in {} min", a.wait.num_minutes());
            let until = Local::now() + a.wait;
            // In short steps: see `at_every`.
            while Local::now() < until && !*stop.borrow() {
                let left = (until - Local::now()).to_std().unwrap_or_default().min(Duration::from_secs(30));
                tokio::select! {
                    _ = tokio::time::sleep(left) => {}
                    _ = stop.changed() => {}
                }
            }
            // Someone may have started it by hand meanwhile.
            let newer = read_history(&self.config(), 1000).unwrap_or_default().iter().rev().any(|r| r.job == name && r.started > run.started);
            if newer {
                return Some(run);
            }
            if *stop.borrow() {
                // cbr ends or has new settings: this failure is the last word for now.
                let last = JobRun { again: false, ..run };
                crate::notify::finished(&self.config(), &last).await;
                return Some(last);
            }
            a.left -= 1;
        }
    }

    /// Run `work` as a job called `name`, visible in the dashboard.
    pub async fn run_with<F>(&self, name: &str, work: impl FnOnce(Arc<JobProgress>) -> F) -> Option<JobRun>
    where
        F: std::future::Future<Output = Option<JobRun>> + Send + 'static,
    {
        let progress = Arc::new(JobProgress::default());
        {
            let mut running = self.running.lock().unwrap();
            if running.contains_key(name) {
                warn!("job '{name}' is already running; skipping");
                return None;
            }
            running.insert(
                name.to_string(),
                RunningJob { since: Utc::now(), progress: progress.clone() },
            );
        }
        let _guard = RunningGuard {
            runner: self,
            name: name.to_string(),
        };
        let started = Utc::now();
        // In its own task, so that a crash in one job does not end its schedule.
        let result = tokio::spawn(work(progress)).await;
        match result {
            Ok(None) => {
                warn!("job '{name}' is already running in another process; skipping");
                None
            }
            Ok(run) => run,
            Err(e) => {
                error!("job '{name}' crashed: {e}");
                let config = self.config();
                let mut run = JobRun::new(&config, name);
                run.started = started;
                run.status = Status::Failed;
                run.messages.push(format!("internal error: {e}"));
                finish_run(&config, &run).await;
                Some(run)
            }
        }
    }

    /// Wait until no job is running.
    pub async fn wait_idle(&self) {
        while !self.running.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// Completes on Ctrl-C or SIGTERM.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let mut close = windows::ctrl_close().expect("install close handler");
        let mut brk = windows::ctrl_break().expect("install break handler");
        let mut shutdown = windows::ctrl_shutdown().expect("install shutdown handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = close.recv() => {}
            _ = brk.recv() => {}
            _ = shutdown.recv() => {}
        }
    }
}

type Timed = (String, Schedule);

/// Everything the daemon does on a schedule.
fn timetable(config: &Config) -> Result<Vec<Timed>> {
    let mut out = Vec::new();
    for (name, job) in &config.jobs {
        if let Some(expr) = &job.schedule {
            out.push((name.clone(), parse_schedule(expr)?));
        }
        if let Some(expr) = &job.drill_schedule {
            out.push((format!("{DRILL_PREFIX}{name}"), parse_schedule(expr)?));
        }
    }
    for (name, repo) in &config.repositories {
        if let Some(expr) = &repo.check_schedule {
            out.push((format!("{CHECK_PREFIX}{name}"), parse_schedule(expr)?));
        }
    }
    Ok(out)
}

/// Do `action` at every time of the schedule, until `stop` changes.
async fn at_every<F: std::future::Future<Output = ()>>(
    name: &str,
    schedule: &Schedule,
    mut stop: watch::Receiver<bool>,
    action: impl Fn() -> F,
) {
    while !*stop.borrow() {
        let Some(next) = schedule.upcoming(Local).next() else {
            info!("'{name}': schedule has no future runs");
            return;
        };
        info!("'{name}': next run at {}", next.format("%Y-%m-%d %H:%M:%S %Z"));
        // Sleep in short steps against the wall clock so suspend/resume and
        // clock changes do not make us miss a run.
        loop {
            let now = Local::now();
            if now >= next {
                break;
            }
            let wait = (next - now).to_std().unwrap_or_default().min(Duration::from_secs(30));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stop.changed() => return,
            }
        }
        if !*stop.borrow() {
            action().await;
        }
    }
}

/// Start waiting for all scheduled times. `catch_up`: also make up for missed runs.
fn start_schedules(runner: &Arc<JobRunner>, stop: &watch::Receiver<bool>, catch_up: bool) -> Vec<tokio::task::JoinHandle<()>> {
    let config = runner.config();
    for w in config.warnings() {
        warn!("{w}");
    }
    let scheduled = timetable(&config).unwrap_or_default(); // the expressions were checked while loading
    info!("{} scheduled job(s)", scheduled.len());
    let history = if catch_up { read_history(&config, usize::MAX).unwrap_or_default() } else { Vec::new() };
    let mut handles = Vec::new();
    for (name, schedule) in scheduled {
        let overdue = config.jobs.get(&name).is_some_and(|j| j.catch_up)
            && history
                .iter()
                .rev()
                .find(|r| r.job == name)
                .is_some_and(|r| missed_run(&schedule, r.started, Local::now()));
        let (runner, stop) = (runner.clone(), stop.clone());
        handles.push(tokio::spawn(async move {
            if overdue {
                info!("job '{name}': a scheduled run was missed; catching up");
                runner.run_scheduled(&name, &schedule, stop.clone()).await;
            }
            at_every(&name, &schedule, stop.clone(), || async {
                info!("job '{name}': starting");
                if let Some(run) = runner.run_scheduled(&name, &schedule, stop.clone()).await {
                    let took = (run.finished - run.started).num_milliseconds() as f64 / 1000.0;
                    info!("job '{name}': finished with status {} in {took:.1}s", run.status);
                }
            })
            .await;
        }));
    }
    let report = config.email.as_ref().and_then(|m| m.report_schedule.as_deref()).and_then(|e| parse_schedule(e).ok());
    if let Some(schedule) = report {
        let stop = stop.clone();
        handles.push(tokio::spawn(async move {
            at_every("e-mail report", &schedule, stop, || async {
                if let Err(e) = crate::notify::send_report(&config).await {
                    warn!("could not send the report: {e:#}");
                }
            })
            .await;
        }));
    }
    handles
}

/// Completes when the service manager asks to read the settings again.
async fn reload_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut hup) = signal(SignalKind::hangup()) {
            hup.recv().await;
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// The access token of the dashboard, if one is set.
fn web_token(config: &Config) -> Result<Option<String>> {
    let Some(t) = &config.web.token else { return Ok(None) };
    let token = crate::config::expand_env(t)?.trim().to_string();
    if token.is_empty() {
        bail!("the [web] token is empty");
    }
    if token.len() < 16 {
        warn!("the [web] token is short; use e.g. `openssl rand -hex 32`");
    }
    Ok(Some(token))
}

/// Run all scheduled jobs forever, optionally serving the web dashboard on `web`.
/// On SIGINT/SIGTERM, running jobs are allowed to finish. SIGHUP reads the settings again.
pub async fn daemon(config: Arc<Config>, web: Option<String>) -> Result<()> {
    if timetable(&config)?.is_empty() && web.is_none() && config.web.https_listen.is_none() {
        bail!("no job has a `schedule` and the web dashboard is off; nothing to do");
    }
    info!("cbr daemon started");
    let runner = JobRunner::new(config.clone());
    let mut changed = runner.config.subscribe();
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut handles = Vec::new();
    let encrypted = config.web.https_listen.clone();
    if web.is_some() || encrypted.is_some() {
        let token = web_token(&config)?;
        let closed = token.is_some() || !crate::users::load(&config)?.is_empty();
        let dashboard = crate::web::Dashboard::new(runner.clone(), token, stop_rx.clone());
        if let Some(addr) = web {
            let (listener, dashboard) = (crate::web::bind(&addr, closed).await?, dashboard.clone());
            handles.push(tokio::spawn(async move {
                if let Err(e) = dashboard.http(listener).await {
                    error!("web dashboard stopped: {e:#}");
                }
            }));
        }
        if let Some(addr) = encrypted {
            if !closed {
                bail!("HTTPS for the dashboard needs people who can sign in: cbr user password");
            }
            let listener = crate::web::bind(&addr, closed).await?;
            let identity = crate::https::identity(&config)?;
            handles.push(tokio::spawn(async move {
                if let Err(e) = dashboard.https(listener, &identity).await {
                    error!("web dashboard over HTTPS stopped: {e:#}");
                }
            }));
        }
    }
    drill::remove_leftovers(&config);
    handles.push(tokio::spawn(crate::fleet::run(runner.clone(), stop_rx.clone())));
    handles.push(tokio::spawn(crate::late::watch(runner.clone(), stop_rx.clone())));

    let stop = shutdown_signal();
    tokio::pin!(stop);
    let mut first = true;
    loop {
        // Each set of schedules lasts until the settings change.
        let (end, ended) = watch::channel(false);
        let mut schedules = start_schedules(&runner, &ended, first);
        first = false;
        let stopping = loop {
            tokio::select! {
                _ = &mut stop => break true,
                _ = changed.changed() => break false,
                _ = reload_signal() => {
                    let Some(file) = &runner.config().file else { continue };
                    match Config::load(file) {
                        Ok(new) => runner.set_config(new),
                        Err(e) => error!("the settings were not changed: {e:#}"),
                    }
                }
            }
        };
        let _ = end.send(true);
        // Runs that have started finish, also when the settings change.
        handles.append(&mut schedules);
        if stopping {
            break;
        }
        handles.retain(|h| !h.is_finished());
        info!("using the new settings");
    }

    info!("shutdown requested; waiting for running jobs to finish (Ctrl-C again to force)");
    let _ = stop_tx.send(true);
    let wait_all = async {
        futures::future::join_all(handles).await;
        runner.wait_idle().await; // jobs started from the dashboard
    };
    tokio::select! {
        _ = wait_all => {}
        _ = shutdown_signal() => warn!("forced shutdown"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, TimeZone, Timelike, Weekday};

    #[test]
    fn tries_again_only_before_the_next_run() {
        let now = Local.with_ymd_and_hms(2026, 6, 6, 12, 0, 30).unwrap();
        let worth = |expr: &str, retries, wait| {
            let job = JobConfig { retries, retry_wait_minutes: wait, ..Default::default() };
            Again::new(&job, &parse_schedule(expr).unwrap()).worth_it(now)
        };
        assert!(worth("0 2 * * *", 1, None));
        assert!(!worth("0 2 * * *", 0, None));
        assert!(!worth("*/5 * * * *", 3, None), "the next run is sooner");
        assert!(worth("*/5 * * * *", 3, Some(2)));
    }

    #[tokio::test]
    async fn a_failed_run_is_tried_again() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.general.state_dir = tmp.path().join("state");
        // Fails each time: there is no such repository.
        config.jobs.insert("j".into(), JobConfig { repository: "gone".into(), retries: 2, retry_wait_minutes: Some(0), ..Default::default() });
        let runner = JobRunner::new(Arc::new(config));
        let (_end, stop) = watch::channel(false);
        let last = runner.run_scheduled("j", &parse_schedule("0 2 1 1 *").unwrap(), stop).await.unwrap();
        assert!(!last.again);
        let runs = read_history(&runner.config(), 10).unwrap();
        assert_eq!(runs.iter().map(|r| r.again).collect::<Vec<_>>(), [true, true, false]);
        assert!(runs[0].messages.iter().any(|m| m.contains("tries again")), "{:?}", runs[0].messages);
    }

    #[test]
    fn five_field_weekdays_follow_standard_cron() {
        // 02:30 Monday-Friday
        let s = parse_schedule("30 2 * * 1-5").unwrap();
        let start = Local.with_ymd_and_hms(2026, 6, 6, 12, 0, 0).unwrap(); // a Saturday
        let runs: Vec<_> = s.after(&start).take(5).collect();
        let days: Vec<_> = runs.iter().map(|d| d.weekday()).collect();
        assert_eq!(
            days,
            [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri]
        );
        assert!(runs.iter().all(|d| d.hour() == 2 && d.minute() == 30));
    }

    #[test]
    fn sunday_is_zero_or_seven() {
        let start = Local.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        for expr in ["0 3 * * 0", "0 3 * * 7", "0 3 * * SUN"] {
            let next = parse_schedule(expr).unwrap().after(&start).next().unwrap();
            assert_eq!(next.weekday(), Weekday::Sun, "{expr}");
        }
        let all: Vec<_> = parse_schedule("0 3 * * 1-7")
            .unwrap()
            .after(&start)
            .take(7)
            .map(|d| d.weekday())
            .collect();
        assert_eq!(all.len(), 7);
    }

    #[test]
    fn shortcuts_and_six_fields() {
        assert!(parse_schedule("@daily").is_ok());
        assert!(parse_schedule("0 0 */6 * * *").is_ok());
        assert!(parse_schedule("* * *").is_err());
    }

    #[test]
    fn weekday_ranges_and_steps() {
        for (field, want) in [
            ("0-7", "1,2,3,4,5,6,7"),
            ("0-6", "1,2,3,4,5,6,7"),
            ("5-7", "6,7,1"),
            ("2-7/2", "3,5,7"),
            ("1/2", "2,4,6"),
            ("0,7", "1"),
            ("MON-FRI", "MON-FRI"),
            ("*/2", "*/2"),
        ] {
            assert_eq!(convert_dow(field).unwrap(), want, "{field}");
        }
        for bad in ["8", "5-2", "1-5/0"] {
            assert!(convert_dow(bad).is_err(), "{bad}");
        }
        assert!(restricts_both_days("0 2 1 * MON"));
        assert!(!restricts_both_days("0 2 * * MON"));
    }

    #[test]
    fn detects_missed_runs() {
        let s = parse_schedule("0 2 * * *").unwrap();
        let now = Local.with_ymd_and_hms(2026, 6, 10, 9, 0, 0).unwrap();
        let at = |d, h| Local.with_ymd_and_hms(2026, 6, d, h, 0, 0).unwrap().with_timezone(&Utc);
        assert!(missed_run(&s, at(9, 2), now));
        assert!(!missed_run(&s, at(10, 3), now));
    }

    fn test_config(dir: &std::path::Path) -> Config {
        let mut c = Config::default();
        c.general.state_dir = dir.to_path_buf();
        c
    }

    #[test]
    fn history_survives_damage_and_is_trimmed() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        for i in 0..10 {
            record_history(&config, &JobRun::new(&config, &format!("j{i}"))).unwrap();
        }
        let path = history_path(&config);
        let mut raw = std::fs::read(&path).unwrap();
        raw.splice(0..0, *b"\xff\xfe broken\n");
        std::fs::write(&path, raw).unwrap();
        let runs = read_history(&config, 3).unwrap();
        let names: Vec<_> = runs.iter().map(|r| r.job.as_str()).collect();
        assert_eq!(names, ["j7", "j8", "j9"]);
        assert_eq!(read_history(&config, 100).unwrap().len(), 10);
        trim_history(&path, 4).unwrap();
        assert_eq!(read_history(&config, 100).unwrap().len(), 4);
        // The last line was cut short: the next run is still readable.
        let raw = std::fs::read(&path).unwrap();
        std::fs::write(&path, &raw[..raw.len() - 20]).unwrap();
        record_history(&config, &JobRun::new(&config, "j9")).unwrap();
        assert_eq!(read_history(&config, 100).unwrap().len(), 4);
    }

    #[test]
    fn job_lock_excludes_other_holders() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let held = JobLock::acquire(&config, "../odd name").unwrap().unwrap();
        assert!(JobLock::acquire(&config, "../odd name").unwrap().is_none());
        assert!(JobLock::acquire(&config, "other").unwrap().is_some());
        // As in a process that is just being started.
        let _copy = held.file.try_clone().unwrap();
        drop(held);
        assert!(JobLock::acquire(&config, "../odd name").unwrap().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_timeout_stops_the_command() {
        let started = std::time::Instant::now();
        let limit = Some(Duration::from_millis(200));
        assert!(run_hook("sleep 30; true", &[], limit).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        run_hook("true", &[], limit).await.unwrap();
        // The error text is reported, and a background process does not hold things up.
        let started = std::time::Instant::now();
        let err = run_hook("sleep 20 & echo refused >&2; exit 3", &[], None).await.unwrap_err();
        assert!(err.to_string().contains("refused"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

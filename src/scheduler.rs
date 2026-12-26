//! Job runner and cron scheduler daemon.

use crate::backup::{backup, BackupOptions};
use crate::config::{Config, JobConfig};
use crate::model::SnapshotStats;
use crate::{copy, maintenance, open_repo};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Local, Utc};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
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
        if s.chars().all(|c| c.is_ascii_digit()) && !s.is_empty() {
            let n: u32 = s.parse()?;
            if n > 7 {
                bail!("day of week {n} is out of range 0-7");
            }
            Ok(Some(n))
        } else {
            Ok(None)
        }
    };
    let mut parts = Vec::new();
    for item in field.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, s)) => (r, Some(s)),
            None => (item, None),
        };
        let step_suffix = step.map(|s| format!("/{s}")).unwrap_or_default();
        if let Some((a, b)) = range.split_once('-') {
            match (num(a)?, num(b)?) {
                (Some(a), Some(7)) if a > 0 => {
                    // e.g. 1-7 (Mon..Sun): Mon..Sat plus Sunday
                    parts.push(format!("{}-7{step_suffix}", a + 1));
                    parts.push("1".into());
                }
                (Some(a), Some(b)) => parts.push(format!("{}-{}{step_suffix}", a % 7 + 1, b % 7 + 1)),
                _ => parts.push(item.to_string()),
            }
        } else {
            match num(range)? {
                Some(n) => parts.push(format!("{}{step_suffix}", n % 7 + 1)),
                None => parts.push(item.to_string()),
            }
        }
    }
    Ok(parts.join(","))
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
}

impl JobRun {
    fn warn(&mut self, msg: String) {
        warn!("{msg}");
        if self.status == Status::Success {
            self.status = Status::Warning;
        }
        self.messages.push(msg);
    }
}

async fn run_hook(cmd: &str, envs: &[(&str, String)]) -> Result<()> {
    #[cfg(unix)]
    let mut command = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    };
    #[cfg(not(unix))]
    let mut command = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    };
    for (k, v) in envs {
        command.env(k, v);
    }
    let status = command
        .status()
        .await
        .with_context(|| format!("running '{cmd}'"))?;
    if !status.success() {
        bail!("'{cmd}' exited with {status}");
    }
    Ok(())
}

/// Run a job end to end. Never returns an error: failures are part of the result.
pub async fn run_job(config: &Config, name: &str) -> JobRun {
    let mut run = JobRun {
        job: name.into(),
        hostname: crate::repo::hostname(),
        status: Status::Success,
        started: Utc::now(),
        finished: Utc::now(),
        repository: String::new(),
        snapshot: None,
        stats: None,
        forgotten_snapshots: 0,
        pruned_chunks: 0,
        copied: Vec::new(),
        messages: Vec::new(),
    };
    let job = match config.job(name) {
        Ok(j) => j.clone(),
        Err(e) => {
            run.status = Status::Failed;
            run.messages.push(format!("{e:#}"));
            return run;
        }
    };
    run.repository = job.repository.clone();

    if let Err(e) = run_steps(config, name, &job, &mut run).await {
        error!("job '{name}' failed: {e:#}");
        run.status = Status::Failed;
        run.messages.push(format!("{e:#}"));
    }

    if let Some(cmd) = &job.post_command {
        let envs = [
            ("CBR_JOB", name.to_string()),
            ("CBR_STATUS", run.status.to_string()),
            ("CBR_SNAPSHOT", run.snapshot.clone().unwrap_or_default()),
        ];
        if let Err(e) = run_hook(cmd, &envs).await {
            run.warn(format!("post_command failed: {e:#}"));
        }
    }
    run.finished = Utc::now();

    if let Err(e) = record_history(config, &run) {
        warn!("could not write job history: {e:#}");
    }
    if let Some(url) = job.webhook_url.as_ref().or(config.general.webhook_url.as_ref()) {
        if let Err(e) = notify(url, &run).await {
            warn!("webhook notification failed: {e:#}");
        }
    }
    run
}

async fn run_steps(config: &Config, name: &str, job: &JobConfig, run: &mut JobRun) -> Result<()> {
    if let Some(cmd) = &job.pre_command {
        run_hook(cmd, &[("CBR_JOB", name.to_string())])
            .await
            .context("pre_command failed")?;
    }
    let repo = open_repo(config, &job.repository, false).await?;
    info!("job '{name}': backing up to '{}'", job.repository);
    let snap = backup(
        &repo,
        &BackupOptions {
            job: name.into(),
            sources: job.sources.clone(),
            exclude: job.exclude.clone(),
            tags: job.tags.clone(),
            one_file_system: job.one_file_system,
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

    if let Some(policy) = &job.retention {
        let (forgotten, pruned) = apply_retention(&repo, policy, name, job.prune, run).await;
        run.forgotten_snapshots += forgotten;
        run.pruned_chunks += pruned;
    }

    for target in &job.copy_to {
        let result: Result<()> = async {
            let dst = open_repo(config, target, false).await?;
            let copied = copy::copy(&repo, &dst, Some(name)).await?;
            run.copied.extend(copied.iter().map(|id| format!("{target}:{}", &id[..8])));
            if let Some(policy) = &job.retention {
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
    Ok(())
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

async fn notify(url: &str, run: &JobRun) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    client.post(url).json(run).send().await?.error_for_status()?;
    Ok(())
}

fn history_path(config: &Config) -> std::path::PathBuf {
    config.general.state_dir.join("history.jsonl")
}

fn record_history(config: &Config, run: &JobRun) -> Result<()> {
    std::fs::create_dir_all(&config.general.state_dir)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(history_path(config))?;
    writeln!(f, "{}", serde_json::to_string(run)?)?;
    Ok(())
}

/// The last `limit` job runs, oldest first.
pub fn read_history(config: &Config, limit: usize) -> Result<Vec<JobRun>> {
    let path = history_path(config);
    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut runs: Vec<JobRun> = std::io::BufReader::new(file)
        .lines()
        .map_while(|l| l.ok())
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect();
    let skip = runs.len().saturating_sub(limit);
    Ok(runs.split_off(skip))
}

/// Runs jobs while making sure the same job never runs twice at the same time.
pub struct JobRunner {
    pub config: Arc<Config>,
    running: std::sync::Mutex<std::collections::HashMap<String, DateTime<Utc>>>,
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
            config,
            running: Default::default(),
        })
    }

    /// Jobs currently running, with their start time.
    pub fn running(&self) -> std::collections::HashMap<String, DateTime<Utc>> {
        self.running.lock().unwrap().clone()
    }

    /// Run a job; returns `None` without doing anything if it is already running.
    pub async fn run(&self, name: &str) -> Option<JobRun> {
        {
            let mut running = self.running.lock().unwrap();
            if running.contains_key(name) {
                warn!("job '{name}' is already running; skipping");
                return None;
            }
            running.insert(name.to_string(), Utc::now());
        }
        let _guard = RunningGuard {
            runner: self,
            name: name.to_string(),
        };
        Some(run_job(&self.config, name).await)
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Run all scheduled jobs forever, optionally serving the web dashboard on `web`.
/// On SIGINT/SIGTERM, running jobs are allowed to finish.
pub async fn daemon(config: Arc<Config>, web: Option<String>) -> Result<()> {
    let mut scheduled = Vec::new();
    for (name, job) in &config.jobs {
        if let Some(expr) = &job.schedule {
            scheduled.push((name.clone(), parse_schedule(expr)?));
        }
    }
    if scheduled.is_empty() && web.is_none() {
        bail!("no job has a `schedule` and the web dashboard is off; nothing to do");
    }
    info!("cbr daemon started with {} scheduled job(s)", scheduled.len());

    let runner = JobRunner::new(config.clone());
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut handles = Vec::new();
    if let Some(addr) = web {
        let token = match &config.web.token {
            Some(t) => Some(crate::config::expand_env(t)?),
            None => None,
        };
        let listener = crate::web::bind(&addr, token.is_some()).await?;
        let (runner, stop) = (runner.clone(), stop_rx.clone());
        handles.push(tokio::spawn(async move {
            if let Err(e) = crate::web::serve(listener, runner, token, stop).await {
                error!("web dashboard stopped: {e:#}");
            }
        }));
    }
    for (name, schedule) in scheduled {
        let runner = runner.clone();
        let mut stop = stop_rx.clone();
        handles.push(tokio::spawn(async move {
            loop {
                let Some(next) = schedule.upcoming(Local).next() else {
                    info!("job '{name}': schedule has no future runs");
                    break;
                };
                info!("job '{name}': next run at {}", next.format("%Y-%m-%d %H:%M:%S %Z"));
                // Sleep in short steps against the wall clock so suspend/resume and
                // clock changes do not make us miss a run.
                loop {
                    let now = Local::now();
                    if now >= next {
                        break;
                    }
                    let wait = (next - now)
                        .to_std()
                        .unwrap_or_default()
                        .min(Duration::from_secs(30));
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = stop.changed() => return,
                    }
                }
                if *stop.borrow() {
                    return;
                }
                info!("job '{name}': starting");
                let Some(run) = runner.run(&name).await else { continue };
                info!(
                    "job '{name}': finished with status {} in {:.1}s",
                    run.status,
                    (run.finished - run.started).num_milliseconds() as f64 / 1000.0
                );
                if *stop.borrow() {
                    return;
                }
            }
        }));
    }

    shutdown_signal().await;
    info!("shutdown requested; waiting for running jobs to finish (Ctrl-C again to force)");
    let _ = stop_tx.send(true);
    let wait_all = futures::future::join_all(handles);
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
}

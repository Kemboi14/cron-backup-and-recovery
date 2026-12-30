//! Backups that are too old, whatever the reason: a job that fails, never starts, or was switched
//! off. The other alerts speak about runs; this one also speaks when nothing runs at all.

use crate::config::{Config, JobConfig};
use crate::scheduler::{self, JobRun, JobRunner, Status};
use crate::{notify, users};
use anyhow::Result;
use chrono::{DateTime, Duration, Local, Utc};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{info, warn};

const EVERY: std::time::Duration = std::time::Duration::from_secs(300);
/// After a start or a sleep, jobs that catch up get a chance first.
const GRACE_MINUTES: i64 = 30;

/// Whether the newest backup of a job is older than `max_age_hours` allows.
pub fn is_late(name: &str, job: &JobConfig, runs: &[JobRun], now: DateTime<Utc>) -> bool {
    let Some(hours) = job.max_age_hours.filter(|h| *h > 0) else { return false };
    let of_job = || runs.iter().filter(|r| r.job == name);
    let good = of_job().rev().find(|r| r.status != Status::Failed && r.snapshot.is_some());
    // Without any backup, count from the first try: a new job is not late yet.
    let since = good.map(|r| r.finished).or_else(|| of_job().next().map(|r| r.started));
    since.is_some_and(|t| now - t > Duration::hours(hours.into()))
}

fn file(config: &Config) -> PathBuf {
    config.general.state_dir.join("late.json")
}

/// What people have not been told yet, one line per job.
fn news(config: &Config, running: &BTreeSet<String>, now: DateTime<Utc>) -> Result<Vec<String>> {
    let told: BTreeSet<String> = users::read(&file(config))?;
    if told.is_empty() && config.jobs.values().all(|j| j.max_age_hours.unwrap_or(0) == 0) {
        return Ok(Vec::new());
    }
    let runs = scheduler::read_history(config, usize::MAX)?;
    let (mut out, mut late) = (Vec::new(), BTreeSet::new());
    for (name, job) in &config.jobs {
        if !is_late(name, job, &runs, now) {
            if told.contains(name) && job.max_age_hours.unwrap_or(0) > 0 {
                out.push(format!("{name} has a recent backup again"));
            }
        } else if told.contains(name) {
            late.insert(name.clone());
        } else if !running.contains(name) {
            let newest = runs.iter().rev().find(|r| r.job == *name && r.status != Status::Failed && r.snapshot.is_some());
            let newest = newest.map_or("there is none".into(), |r| format!("the newest is from {}", r.finished.with_timezone(&Local).format("%Y-%m-%d %H:%M")));
            out.push(format!("{name} has no backup of the last {} hours: {newest}", job.max_age_hours.unwrap_or(0)));
            late.insert(name.clone());
        }
    }
    if late != told {
        users::replace(&file(config), &serde_json::to_vec(&late)?)?;
    }
    Ok(out)
}

/// In the daemon: tell people about each late job once.
pub async fn watch(runner: Arc<JobRunner>, mut stop: watch::Receiver<bool>) {
    let (mut awake, mut last) = (Utc::now(), Utc::now());
    loop {
        tokio::select! {
            _ = tokio::time::sleep(EVERY) => {}
            _ = stop.changed() => return,
        }
        if Utc::now() - last > Duration::minutes(15) {
            awake = Utc::now();
        }
        last = Utc::now();
        if last - awake < Duration::minutes(GRACE_MINUTES) {
            continue;
        }
        let (config, running) = (runner.config(), runner.running().into_keys().collect());
        let settings = config.clone();
        match tokio::task::spawn_blocking(move || news(&settings, &running, Utc::now())).await.unwrap_or_else(|e| Err(e.into())) {
            Ok(news) if news.is_empty() => {}
            Ok(news) => {
                news.iter().for_each(|n| info!("{n}"));
                let title = format!("Backups on {}: {}", crate::repo::hostname(), if news.len() == 1 { news[0].clone() } else { format!("{} messages", news.len()) });
                notify::tell(&config, "late", &title, &news.join("\n")).await;
            }
            Err(e) => warn!("could not check the age of the backups: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_once_that_a_backup_is_too_old() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.general.state_dir = tmp.path().join("state");
        c.jobs.insert("docs".into(), JobConfig { max_age_hours: Some(24), ..Default::default() });
        c.jobs.insert("free".into(), JobConfig::default());
        let now = Utc::now();
        let run = |hours: i64, status, snapshot: Option<&str>| {
            let mut r = JobRun::new(&c, "docs");
            (r.started, r.finished, r.status, r.snapshot) = (now - Duration::hours(hours), now - Duration::hours(hours), status, snapshot.map(Into::into));
            r
        };
        let late = |runs: &[JobRun]| is_late("docs", &c.jobs["docs"], runs, now);
        assert!(!late(&[]), "a new job");
        assert!(!late(&[run(3, Status::Failed, None)]), "it still has time");
        assert!(late(&[run(30, Status::Failed, None), run(3, Status::Failed, None)]));
        assert!(!late(&[run(30, Status::Success, Some("a")), run(3, Status::Warning, Some("b"))]));
        assert!(!is_late("docs", &c.jobs["free"], &[run(3000, Status::Success, Some("a"))], now));

        let none = BTreeSet::new();
        assert!(news(&c, &none, now).unwrap().is_empty());
        scheduler::record_history(&c, &run(30, Status::Success, Some("a"))).unwrap();
        scheduler::record_history(&c, &run(3, Status::Failed, None)).unwrap();
        assert!(news(&c, &["docs".to_string()].into(), now).unwrap().is_empty(), "it is running");
        assert!(news(&c, &none, now).unwrap()[0].starts_with("docs has no backup of the last 24 hours"));
        assert!(news(&c, &none, now).unwrap().is_empty(), "only once");
        scheduler::record_history(&c, &run(0, Status::Success, Some("b"))).unwrap();
        assert_eq!(news(&c, &none, now).unwrap(), ["docs has a recent backup again"]);
        assert!(news(&c, &none, now).unwrap().is_empty());
    }
}

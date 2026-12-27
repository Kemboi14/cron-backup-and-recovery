//! Grandfather-father-son retention ("keep the last 7 daily, 4 weekly, 12 monthly ...").

use crate::config::Retention;
use crate::model::Snapshot;
use chrono::Local;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct Decision {
    pub snapshot: Snapshot,
    pub keep: bool,
    pub reasons: Vec<&'static str>,
}

/// Decide which snapshots to keep. Snapshots are grouped by (job, hostname) and the
/// policy is applied to every group separately. An empty policy keeps everything.
pub fn apply(snapshots: &[Snapshot], policy: &Retention) -> Vec<Decision> {
    let mut groups: BTreeMap<(String, String), Vec<&Snapshot>> = BTreeMap::new();
    for s in snapshots {
        groups
            .entry((s.job.clone(), s.hostname.clone()))
            .or_default()
            .push(s);
    }

    let mut out = Vec::new();
    for (_, mut group) in groups {
        group.sort_by_key(|s| std::cmp::Reverse(s.time)); // newest first
        if policy.is_empty() {
            out.extend(group.into_iter().map(|s| Decision {
                snapshot: s.clone(),
                keep: true,
                reasons: vec!["no policy"],
            }));
            continue;
        }

        // Everything up to the newest suspicious snapshot stays.
        let alarm = group.iter().filter(|s| s.alarm.is_some()).map(|s| s.time).max();
        let mut last = policy.keep_last.unwrap_or(0);
        let mut buckets: Vec<(&'static str, &'static str, usize, Option<String>)> = vec![
            ("hourly", "%Y-%m-%d %H", policy.keep_hourly.unwrap_or(0), None),
            ("daily", "%Y-%m-%d", policy.keep_daily.unwrap_or(0), None),
            ("weekly", "%G-W%V", policy.keep_weekly.unwrap_or(0), None),
            ("monthly", "%Y-%m", policy.keep_monthly.unwrap_or(0), None),
            ("yearly", "%Y", policy.keep_yearly.unwrap_or(0), None),
        ];

        for s in group {
            let mut reasons = Vec::new();
            if last > 0 {
                last -= 1;
                reasons.push("last");
            }
            let local = s.time.with_timezone(&Local);
            for (name, fmt, remaining, prev) in buckets.iter_mut() {
                if *remaining == 0 {
                    continue;
                }
                let key = local.format(fmt).to_string();
                if prev.as_deref() != Some(key.as_str()) {
                    *prev = Some(key);
                    *remaining -= 1;
                    reasons.push(name);
                }
            }
            if alarm.is_some_and(|t| s.time <= t) {
                reasons.push("alarm");
            }
            out.push(Decision {
                snapshot: s.clone(),
                keep: !reasons.is_empty(),
                reasons,
            });
        }
    }
    out.sort_by_key(|d| d.snapshot.time);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SnapshotStats;
    use chrono::{Duration, TimeZone, Utc};

    fn snap(i: usize, hours_ago: i64) -> Snapshot {
        let base = Utc.with_ymd_and_hms(2026, 6, 30, 12, 0, 0).unwrap();
        Snapshot {
            id: format!("{i:032}"),
            time: base - Duration::hours(hours_ago),
            hostname: "h".into(),
            job: "j".into(),
            paths: vec![],
            tags: vec![],
            parent: None,
            stats: SnapshotStats::default(),
            alarm: None,
        }
    }

    #[test]
    fn keep_last() {
        let snaps: Vec<_> = (0..10).map(|i| snap(i, i as i64)).collect();
        let policy = Retention { keep_last: Some(3), ..Default::default() };
        let kept: Vec<_> = apply(&snaps, &policy).into_iter().filter(|d| d.keep).collect();
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(|d| d.snapshot.time >= snaps[2].time));
    }

    #[test]
    fn keep_daily_picks_newest_per_day() {
        // 4 snapshots per day (every 6h) for 10 days
        let snaps: Vec<_> = (0..40).map(|i| snap(i, i as i64 * 6)).collect();
        let policy = Retention { keep_daily: Some(5), ..Default::default() };
        let kept: Vec<_> = apply(&snaps, &policy).into_iter().filter(|d| d.keep).collect();
        assert_eq!(kept.len(), 5);
        let mut days: Vec<_> = kept
            .iter()
            .map(|d| d.snapshot.time.with_timezone(&Local).date_naive())
            .collect();
        days.dedup();
        assert_eq!(days.len(), 5);
    }

    #[test]
    fn an_alarm_keeps_everything_before_it() {
        let mut snaps: Vec<_> = (0..6).map(|i| snap(i, i as i64)).collect();
        snaps[2].alarm = Some("encrypted".into());
        let policy = Retention { keep_last: Some(1), ..Default::default() };
        let gone: Vec<_> = apply(&snaps, &policy).into_iter().filter(|d| !d.keep).map(|d| d.snapshot.id).collect();
        assert_eq!(gone, [snaps[1].id.clone()], "only the newer one that the policy drops");
    }

    #[test]
    fn empty_policy_keeps_all() {
        let snaps: Vec<_> = (0..5).map(|i| snap(i, i as i64)).collect();
        assert!(apply(&snaps, &Retention::default()).iter().all(|d| d.keep));
    }
}

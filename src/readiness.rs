//! "Could I recover today?" Answers it from the config and the job history alone, so it is
//! quick, works offline and can run in the dashboard.

use crate::config::{Config, JobConfig, RepoConfig};
use crate::drill::{span, DRILL_PREFIX};
use crate::kit;
use crate::scheduler::{parse_schedule, JobRun, Status, CHECK_PREFIX};
use chrono::{DateTime, Local, Utc};
use serde::Serialize;
use std::path::Path;

/// Older results say little about today's backups.
const CHECK_MAX_DAYS: i64 = 45;
const DRILL_MAX_DAYS: i64 = 100;
const MANUAL_MAX_DAYS: i64 = 7;

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    /// Recovery probably works, but something is unproven or missing.
    Advice,
    /// Recovery would fail or lose data.
    Problem,
}

#[derive(Serialize, Debug, Clone)]
pub struct Finding {
    pub id: &'static str,
    pub level: Level,
    pub title: String,
    /// One line per job or repository concerned.
    pub details: Vec<String>,
    /// What to do about it. Empty when all is well.
    pub fix: String,
}

/// Collects what is wrong with one question.
struct Question {
    id: &'static str,
    level: Level,
    /// Reasons, each with the jobs or repositories it applies to.
    reasons: Vec<(String, Vec<String>)>,
}

impl Question {
    fn new(id: &'static str) -> Question {
        Question { id, level: Level::Ok, reasons: Vec::new() }
    }

    fn add(&mut self, level: Level, who: &str, reason: impl Into<String>) {
        let reason = reason.into();
        self.level = self.level.max(level);
        match self.reasons.iter_mut().find(|(r, _)| *r == reason) {
            Some((_, names)) => names.push(who.into()),
            None => self.reasons.push((reason, vec![who.into()])),
        }
    }

    fn answer(self, good: &str, wrong: &str, fix: &str) -> Finding {
        let ok = self.level == Level::Ok;
        let line = |(reason, names): (String, Vec<String>)| match names.concat().is_empty() {
            true => reason,
            false => format!("{}: {reason}", names.join(", ")),
        };
        Finding {
            id: self.id,
            level: self.level,
            title: if ok { good } else { wrong }.into(),
            details: self.reasons.into_iter().map(line).collect(),
            fix: if ok { String::new() } else { fix.into() },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Another computer or a cloud service.
    Remote,
    /// A disk of this computer.
    LocalDisk,
    /// The same disk as the original files.
    SameDisk,
}

const NETWORK_FILE_SYSTEMS: [&str; 8] = ["nfs", "nfs4", "cifs", "smb3", "9p", "fuse.sshfs", "ceph", "glusterfs"];

/// Device and file system type of the mount that holds `path`, from the text of /proc/mounts.
fn mount_of<'a>(mounts: &'a str, path: &Path) -> Option<(&'a str, &'a str)> {
    let mut best: Option<(usize, (&str, &str))> = None;
    for line in mounts.lines() {
        let mut fields = line.split(' ');
        let (Some(source), Some(dir), Some(kind)) = (fields.next(), fields.next(), fields.next()) else { continue };
        let dir = dir.replace("\\040", " ");
        if path.starts_with(&dir) && best.is_none_or(|(len, _)| dir.len() >= len) {
            best = Some((dir.len(), (source, kind)));
        }
    }
    best.map(|(_, mount)| mount)
}

/// Where a mount keeps its files, if its type tells.
fn mount_place(source: &str, kind: &str) -> Option<Place> {
    // WSL shows the disks of the same computer as "C:\", with a network file system type.
    // The Linux system itself is normally a file on C:.
    if let ("9p" | "drvfs" | "virtiofs", [letter, b':', ..]) = (kind, source.as_bytes()) {
        return Some(if letter.eq_ignore_ascii_case(&b'c') { Place::SameDisk } else { Place::LocalDisk });
    }
    NETWORK_FILE_SYSTEMS.contains(&kind).then_some(Place::Remote)
}

#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    // The folder may not exist yet: its parent tells on which disk it will be.
    path.ancestors().find_map(|p| std::fs::metadata(p).ok()).map(|m| std::os::unix::fs::MetadataExt::dev(&m))
}

#[cfg(windows)]
fn device(path: &Path) -> Option<u64> {
    path.to_str()?.bytes().next().map(|b| u64::from(b.to_ascii_uppercase()))
}

/// Kind of the file system that holds `path`, or that it will be on.
#[cfg(target_os = "macos")]
fn kind_of(path: &Path) -> Option<String> {
    let path = path.ancestors().find(|p| p.exists())?;
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())).ok()?;
    // SAFETY: `path` is a C string, and the name in `st` ends with a zero once the call succeeds.
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        (libc::statfs(path.as_ptr(), &mut st) == 0).then(|| std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()).to_string_lossy().into_owned())
    }
}

fn place(repo: &RepoConfig, job: &JobConfig) -> Place {
    if !crate::storage::is_local(&repo.backend) {
        return Place::Remote;
    }
    let Some(root) = repo.expanded_options().ok().and_then(|o| o.get("root").cloned()) else {
        return Place::LocalDisk;
    };
    let root = Path::new(&root);
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    if root.to_string_lossy().starts_with("\\\\") {
        return Place::Remote;
    }
    let mounted = mount_of(&mounts, root).and_then(|(source, kind)| mount_place(source, kind));
    if let Some(place @ (Place::Remote | Place::SameDisk)) = mounted {
        return place;
    }
    #[cfg(target_os = "macos")]
    if kind_of(root).is_some_and(|k| ["smbfs", "nfs", "afpfs", "webdav"].contains(&k.as_str())) {
        return Place::Remote;
    }
    let disk = device(root);
    // A Mac keeps everything that people can write on a second volume of the same disk.
    let system = if cfg!(windows) { None } else { device(Path::new(if cfg!(target_os = "macos") { "/Users" } else { "/" })) };
    if disk.is_some() && (disk == system || job.sources.iter().any(|s| device(s) == disk)) {
        return Place::SameDisk;
    }
    Place::LocalDisk
}

/// Whether macOS lets cbr read all files. It keeps this list itself behind the same permission.
#[cfg(target_os = "macos")]
fn may_read_all() -> bool {
    let list = std::fs::File::open("/Library/Application Support/com.apple.TCC/TCC.db");
    !list.is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Whether a Mac protects something in this folder: files of people, and other disks.
#[cfg(any(target_os = "macos", test))]
fn mac_protects(source: &Path) -> bool {
    ["/Users", "/Volumes"].iter().any(|p| source.starts_with(p) || Path::new(p).starts_with(source))
}

fn last<'a>(runs: &'a [JobRun], name: &str) -> Option<&'a JobRun> {
    runs.iter().rev().find(|r| r.job == name)
}

fn age(run: &JobRun, now: DateTime<Utc>) -> i64 {
    (now - run.finished).num_seconds()
}

/// Judge the whole setup. `runs`: the job history, oldest first.
pub fn assess(config: &Config, runs: &[JobRun], now: DateTime<Utc>) -> Vec<Finding> {
    let days = |n: i64| n * 86400;
    let mut fresh = Question::new("backups");
    let mut copies = Question::new("copies");
    let mut away = Question::new("away");
    let mut locked = Question::new("locked");
    let mut intact = Question::new("intact");
    let mut drills = Question::new("drills");

    if config.jobs.is_empty() {
        fresh.add(Level::Problem, "", "No backup job is configured");
    }
    for (name, job) in &config.jobs {
        let backup = runs.iter().rev().find(|r| r.job == *name && r.snapshot.is_some() && r.status != Status::Failed);
        match backup {
            None => fresh.add(Level::Problem, name, "no backup yet"),
            Some(b) => {
                let old = span(age(b, now));
                // One missed run can be a reboot; two are a problem.
                let overdue = job.schedule.as_deref().and_then(|s| parse_schedule(s).ok()).map(|s| {
                    s.after(&b.started.with_timezone(&Local)).nth(1).is_some_and(|due| due.with_timezone(&Utc) < now)
                });
                match overdue {
                    Some(true) => fresh.add(Level::Problem, name, format!("the last good backup is {old} old")),
                    None if age(b, now) > days(MANUAL_MAX_DAYS) => {
                        fresh.add(Level::Advice, name, format!("has no schedule, and the last backup is {old} old"))
                    }
                    _ if last(runs, name).is_some_and(|r| r.status == Status::Failed) => {
                        fresh.add(Level::Problem, name, format!("the last run failed; the backup before it is {old} old"))
                    }
                    _ => {}
                }
            }
        }

        if job.copy_to.is_empty() {
            copies.add(Level::Advice, name, format!("only in {}", job.repository));
        }
        if !std::iter::once(&job.repository).chain(&job.copy_to).filter_map(|r| config.repositories.get(r)).any(|r| r.immutable) {
            locked.add(Level::Advice, name, "someone with control of this computer could delete every copy");
        }
        let best = std::iter::once(&job.repository)
            .chain(&job.copy_to)
            .filter_map(|r| config.repositories.get(r))
            .map(|r| place(r, job))
            .min_by_key(|p| *p as u8);
        match best {
            Some(Place::SameDisk) => away.add(Level::Problem, name, "the backup is on the same disk as this system or the original files"),
            Some(Place::LocalDisk) => away.add(Level::Advice, name, "the backup is on a disk of this computer"),
            _ => {}
        }

        match last(runs, &format!("{DRILL_PREFIX}{name}")) {
            None => drills.add(Level::Advice, name, "a restore was never tested"),
            Some(r) if r.status == Status::Failed => drills.add(
                Level::Problem,
                name, format!("the last restore drill failed: {}", r.messages.first().map(String::as_str).unwrap_or("no message")),
            ),
            Some(r) if age(r, now) > days(DRILL_MAX_DAYS) => {
                drills.add(Level::Advice, name, format!("the last restore drill was {} ago", span(age(r, now))))
            }
            _ => {}
        }
    }

    for name in used_repositories(config) {
        match last(runs, &format!("{CHECK_PREFIX}{name}")) {
            Some(r) if r.status == Status::Failed => intact.add(Level::Problem, name, "the last check failed"),
            Some(r) if age(r, now) > days(CHECK_MAX_DAYS) => {
                intact.add(Level::Advice, name, format!("last checked {} ago", span(age(r, now))))
            }
            None => intact.add(Level::Advice, name, "never checked"),
            _ => {}
        }
    }

    let failed_drill = drills.level == Level::Problem;
    let damaged = intact.level == Level::Problem;

    let mut kits = Question::new("kit");
    match kit::last_kit(config) {
        None => kits.add(Level::Advice, "", "No recovery kit was made on this computer"),
        Some(k) if !k.current => kits.add(Level::Advice, "", format!("The settings changed since the kit was made, {} ago", span((now - k.created).num_seconds()))),
        Some(_) => {}
    }

    let mut alerts = Question::new("alerts");
    let silent: Vec<&str> = match config.email.is_some() || config.general.webhook_url.is_some() {
        true => Vec::new(),
        false => config.jobs.iter().filter(|(_, j)| j.webhook_url.is_none()).map(|(n, _)| n.as_str()).collect(),
    };
    silent.iter().for_each(|n| alerts.add(Level::Advice, n, "no alerts"));

    #[cfg(target_os = "macos")]
    let access = {
        let mut access = Question::new("access");
        let kept_out = !may_read_all();
        let jobs = config.jobs.iter().filter(|(_, job)| kept_out && job.sources.iter().any(|s| mac_protects(s)));
        jobs.for_each(|(name, _)| access.add(Level::Problem, name, "files in Documents, Desktop, Mail and other places can be missing"));
        access.answer("macOS lets cbr read the files", "macOS keeps cbr out of some folders",
            "Open System Settings → Privacy & Security → Full Disk Access, press +, then ⌘⇧G, enter /Library/cbr/cbr and switch it on. Then restart the Mac.")
    };

    vec![
        #[cfg(target_os = "macos")]
        access,
        fresh.answer("Every job has a recent backup", "Some data has no recent backup",
            "Run the jobs now and fix what stops them. `cbr history` shows the messages."),
        away.answer("Backups are kept away from this computer", "Backups could be lost together with this computer",
            "Add a repository on another computer or in the cloud and list it in `copy_to` of the job. If this is a disk you unplug or a synced folder, this advice does not apply."),
        copies.answer("Every backup has a second copy", "Some backups exist only once",
            "Add a second repository to `copy_to` of the job."),
        locked.answer("An attacker cannot delete the backups", "Ransomware could delete the backups too",
            "Keep one copy in a bucket with object lock, which refuses deletion for some time, and set `immutable = true` on it. A disk that is unplugged after each backup protects as well."),
        intact.answer("The stored data was checked recently", if damaged { "A check of the stored data failed" } else { "The stored data is not checked" },
            if damaged { "Open the repository's check in the activity list and follow \"When something is damaged\" in the README." } else { "Set `check_schedule` on the repository, or press \"Check now\" in the dashboard." }),
        drills.answer("Restores were tested recently", if failed_drill { "A restore drill failed" } else { "Restores are not tested" },
            if failed_drill { "Read the message. If data is missing or damaged, do not count on this backup: make a new one and test again with `cbr drill`." } else { "Run `cbr drill --all`, and set `drill_schedule = \"@monthly\"` on each job." }),
        kits.answer("The recovery kit is up to date", "There is no up-to-date recovery kit",
            "Run `cbr recovery-kit` and keep the result away from this computer. Without the password, backups cannot be opened."),
        alerts.answer("Failures are reported", "Nobody is told when a backup fails",
            "Set up e-mail or chat alerts: on the Setup page, or with `[email]` or `webhook_url` in the config."),
    ]
}

/// Repositories that jobs write to.
pub fn used_repositories(config: &Config) -> std::collections::BTreeSet<&str> {
    let jobs = config.jobs.values().flat_map(|j| std::iter::once(&j.repository).chain(&j.copy_to));
    jobs.chain(config.backint.as_ref().map(|b| &b.repository)).map(String::as_str).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn run(job: &str, status: Status, hours_ago: i64) -> JobRun {
        let mut r = JobRun::new(&Config::default(), job);
        r.started = Utc::now() - Duration::hours(hours_ago);
        r.finished = r.started;
        r.status = status;
        r.snapshot = (status != Status::Failed).then(|| "0".repeat(32));
        r
    }

    fn level(config: &Config, runs: &[JobRun], id: &str) -> Level {
        assess(config, runs, Utc::now()).into_iter().find(|f| f.id == id).unwrap().level
    }

    #[test]
    fn judges_a_setup() {
        let mut cfg: Config = toml::from_str(
            r#"
            [repositories.near]
            backend = "fs"
            options = { root = "/" }
            [repositories.far]
            backend = "s3"
            [jobs.j]
            repository = "near"
            sources = ["/"]
            schedule = "0 * * * *"
            "#,
        )
        .unwrap();
        cfg.general.state_dir = std::env::temp_dir().join("cbr-no-such-state");
        assert_eq!(level(&cfg, &[], "backups"), Level::Problem);
        assert_eq!(level(&cfg, &[], "away"), Level::Problem, "same disk");
        assert_eq!(level(&cfg, &[], "drills"), Level::Advice);
        assert_eq!(level(&cfg, &[], "kit"), Level::Advice);
        assert_eq!(level(&cfg, &[run("j", Status::Success, 0)], "backups"), Level::Ok);
        assert_eq!(level(&cfg, &[run("j", Status::Success, 5)], "backups"), Level::Problem);
        assert_eq!(level(&cfg, &[run("j", Status::Success, 0), run("j", Status::Failed, 0)], "backups"), Level::Problem);
        assert_eq!(level(&cfg, &[run("drill:j", Status::Success, 24)], "drills"), Level::Ok);
        assert_eq!(level(&cfg, &[run("drill:j", Status::Failed, 24)], "drills"), Level::Problem);
        assert_eq!(level(&cfg, &[run("drill:j", Status::Success, 24 * 200)], "drills"), Level::Advice);
        cfg.jobs.get_mut("j").unwrap().copy_to = vec!["far".into()];
        assert_eq!(level(&cfg, &[], "away"), Level::Ok);
        assert_eq!(level(&cfg, &[], "copies"), Level::Ok);
        assert_eq!(level(&cfg, &[run("check:near", Status::Success, 1)], "intact"), Level::Advice, "far was not checked");
    }

    #[test]
    fn knows_what_macs_protect() {
        for path in ["/", "/Users", "/Users/ann/Documents", "/Volumes/usb"] {
            assert!(mac_protects(Path::new(path)), "{path}");
        }
        assert!(!mac_protects(Path::new("/etc")) && !mac_protects(Path::new("/Usersold")));
    }

    #[test]
    fn finds_the_mount_of_a_path() {
        let mounts = "/dev/sda1 / ext4 rw 0 0\nnas:/x /mnt/my\\040nas nfs4 rw 0 0\n/dev/sdb /mnt ext4 rw 0 0\n";
        assert_eq!(mount_of(mounts, Path::new("/mnt/my nas/cbr")).unwrap().1, "nfs4");
        assert_eq!(mount_of(mounts, Path::new("/mnt/usb")).unwrap().1, "ext4");
        assert_eq!(mount_place("nas:/backup", "nfs4"), Some(Place::Remote));
        assert_eq!(mount_place("/dev/sdb1", "ext4"), None);
        assert_eq!(mount_place(r"C:\134", "9p"), Some(Place::SameDisk), "WSL: this computer");
        assert_eq!(mount_place(r"D:\134", "9p"), Some(Place::LocalDisk));
        assert_eq!(mount_place(r"\134\134nas\134share", "9p"), Some(Place::Remote));
    }
}

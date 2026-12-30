//! One place that shows the backups of many computers. Each computer reports to the central one
//! every minute, so it also works from behind a firewall, and the central one needs no password
//! of the others. All it can do to them is start one of their own backups.

use crate::config::Config;
use crate::crypto::random_bytes;
use crate::drill::DRILL_PREFIX;
use crate::readiness::{self, Level};
use crate::scheduler::{self, JobRun, JobRunner, Status, CHECK_PREFIX};
use crate::users::{self, base32, Role, Sessions};
use crate::{audit, https, notify};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Duration, Local, Utc};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::sync::watch;
use tokio_rustls::rustls;
use tracing::{info, warn};

/// How often a computer reports, unless something finished in between.
const EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const TICK: std::time::Duration = std::time::Duration::from_secs(10);
const LINK_DAYS: i64 = 7;
const MAX_LINKS: usize = 100;
const MAX_COMPUTERS: usize = 1000;
const MAX_JOBS: usize = 500;
/// Largest report that the central computer reads.
pub const MAX_REPORT: usize = 512 * 1024;

// ---- what a computer reports ----------------------------------------------

/// The state of one computer. Fields that a newer version adds are ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub version: String,
    pub system: String,
    /// Its own dashboard, if others can open it.
    pub address: Option<String>,
    /// The central computer may start its jobs.
    pub may_start: bool,
    pub jobs: Vec<JobState>,
    /// Repositories whose last check failed.
    pub damaged: Vec<String>,
    /// What is wrong in "Ready for an emergency".
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobState {
    pub name: String,
    /// None: it never ran.
    pub status: Option<Status>,
    pub running: bool,
    pub missed: bool,
    /// It failed, but is tried again soon.
    pub again: bool,
    /// The newest backup is older than the job allows.
    pub late: bool,
    pub finished: Option<DateTime<Utc>>,
    pub last_backup: Option<DateTime<Utc>>,
    pub next_run: Option<DateTime<Utc>>,
    pub size: Option<u64>,
    /// Why it did not go well.
    pub message: Option<String>,
}

fn system() -> String {
    if cfg!(target_os = "macos") {
        let out = std::process::Command::new("/usr/bin/sw_vers").arg("-productVersion").output();
        return format!("macOS {}", out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()).trim().into();
    }
    let named = std::fs::read_to_string("/etc/os-release").ok().and_then(|t| {
        t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|n| n.trim_matches('"').to_string())
    });
    named.unwrap_or_else(|| if cfg!(windows) { "Windows".into() } else { std::env::consts::OS.into() })
}

/// How this computer is doing.
pub fn report(config: &Config, runs: &[JobRun], running: &HashSet<String>) -> Report {
    let last = |name: &str| runs.iter().rev().find(|r| r.job == name);
    // A run that is only just due has not been missed.
    let grace = Local::now() - Duration::minutes(5);
    let jobs = config.jobs.iter().map(|(name, job)| {
        let run = last(name);
        let backup = runs.iter().rev().find(|r| r.job == *name && r.status != Status::Failed && r.snapshot.is_some());
        let schedule = job.schedule.as_deref().and_then(|e| scheduler::parse_schedule(e).ok());
        let active = running.contains(name);
        JobState {
            name: name.clone(),
            status: run.map(|r| r.status),
            running: active,
            missed: !active && schedule.as_ref().zip(run).is_some_and(|(s, r)| scheduler::missed_run(s, r.started, grace)),
            again: run.is_some_and(|r| r.again),
            late: crate::late::is_late(name, job, runs, Utc::now()),
            finished: run.map(|r| r.finished),
            last_backup: backup.map(|r| r.finished),
            next_run: schedule.and_then(|s| s.upcoming(Local).next()).map(|t| t.with_timezone(&Utc)),
            size: backup.and_then(|r| r.stats.as_ref()).map(|s| s.total_bytes),
            message: run.filter(|r| r.status != Status::Success).and_then(|r| r.messages.first().cloned()),
        }
    });
    let mut report = Report {
        version: env!("CARGO_PKG_VERSION").into(),
        system: system(),
        address: https::address(config),
        may_start: false,
        jobs: jobs.collect(),
        damaged: config.repositories.keys().filter(|r| last(&format!("{CHECK_PREFIX}{r}")).is_some_and(|r| r.status == Status::Failed)).cloned().collect(),
        problems: readiness::assess(config, runs, Utc::now()).into_iter().filter(|f| f.level == Level::Problem).map(|f| f.title).collect(),
    };
    report.tidy();
    report
}

/// Text from another computer: one line of a sensible length.
fn plain(text: &str, most: usize) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(most).collect::<String>().trim().to_string()
}

impl Report {
    /// Whatever is sent, it stays small and cannot do harm in a terminal, a mail or a link.
    fn tidy(&mut self) {
        self.version = plain(&self.version, 30);
        self.system = plain(&self.system, 80);
        self.address = self.address.take().filter(|a| a.len() < 300 && Url::parse(a).is_ok_and(|u| u.scheme() == "https"));
        self.jobs.truncate(MAX_JOBS);
        for j in &mut self.jobs {
            j.name = plain(&j.name, 100);
            j.message = j.message.take().map(|m| plain(&m, 300));
        }
        for list in [&mut self.damaged, &mut self.problems] {
            list.truncate(50);
            list.iter_mut().for_each(|t| *t = plain(t, 200));
        }
    }

    /// What is wrong enough to tell someone, each with a name that stays the same.
    fn failures(&self) -> Vec<(String, String)> {
        let jobs = self.jobs.iter().filter(|j| j.status == Some(Status::Failed) && !j.again && !j.running);
        jobs.map(|j| (j.name.clone(), format!("backup of {} failed{}", j.name, j.message.as_ref().map(|m| format!(": {m}")).unwrap_or_default())))
            .chain(self.jobs.iter().filter(|j| j.late && !j.running).map(|j| (format!("late:{}", j.name), format!("{} has no recent backup", j.name))))
            .chain(self.damaged.iter().map(|r| (format!("{CHECK_PREFIX}{r}"), format!("the check of the repository {r} failed"))))
            .collect()
    }

    fn state(&self) -> &'static str {
        if self.jobs.iter().any(|j| j.late || j.status == Some(Status::Failed)) || !self.damaged.is_empty() {
            "failed"
        } else if self.jobs.iter().all(|j| j.status.is_none()) {
            "never"
        } else if self.jobs.iter().any(|j| j.missed || j.status == Some(Status::Warning)) || !self.problems.is_empty() {
            "warning"
        } else {
            "success"
        }
    }
}

// ---- the central computer ------------------------------------------------

/// A link with which computers can join, by the checksum of its code.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Link {
    pub by: String,
    /// `by` is one of the users. The link ends when that one is no administrator any more.
    person: bool,
    /// So many computers can still use it.
    pub left: u32,
    pub made: DateTime<Utc>,
}

impl Link {
    pub fn until(&self) -> DateTime<Utc> {
        self.made + Duration::days(LINK_DAYS)
    }
}

type Links = BTreeMap<String, Link>;

/// A computer that joined.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Member {
    name: String,
    /// Checksum of the key it signs in with.
    key: String,
    joined: DateTime<Utc>,
}

type Members = BTreeMap<String, Member>;

/// The last contact with a computer, each in a file of its own.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Contact {
    seen: Option<DateTime<Utc>>,
    report: Option<Report>,
    /// Jobs to start, given to the computer when it reports next.
    start: BTreeSet<String>,
    /// People were told that it is silent.
    told_silent: bool,
    /// Failures that people were told about.
    told: BTreeSet<String>,
}

/// One line of the list.
#[derive(Debug, Clone, Serialize)]
pub struct Computer {
    pub id: String,
    pub name: String,
    pub joined: DateTime<Utc>,
    pub seen: DateTime<Utc>,
    /// `silent`, `failed`, `warning`, `never` or `success`.
    pub state: &'static str,
    /// Jobs that start with the next report.
    pub starting: BTreeSet<String>,
    /// It has an older cbr than this computer.
    pub outdated: bool,
    pub report: Option<Report>,
}

impl Computer {
    /// Jobs, newest backup and version in one line.
    pub fn summary(&self) -> String {
        let Some(r) = &self.report else { return "has not reported yet".into() };
        let newest = r.jobs.iter().filter_map(|j| j.last_backup).max();
        let newest = newest.map_or("no backup yet".into(), |t| format!("newest backup {}", t.with_timezone(&Local).format("%Y-%m-%d %H:%M")));
        format!("{} job(s), {newest}, cbr {}{}", r.jobs.len(), r.version, if self.outdated { " (old)" } else { "" })
    }

    /// What is wrong, for people.
    pub fn troubles(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.state == "silent" {
            out.push(format!("no contact since {}", self.seen.with_timezone(&Local).format("%Y-%m-%d %H:%M")));
        }
        out.extend(self.report.iter().flat_map(|r| r.failures()).map(|(_, text)| text));
        out
    }
}

/// Whether version `a` came before `b`.
fn older(a: &str, b: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|p| p.parse::<u32>().ok()).collect::<Option<Vec<_>>>();
    matches!((parts(a), parts(b)), (Some(a), Some(b)) if a < b)
}

fn dir(config: &Config) -> PathBuf {
    config.general.state_dir.join("computers")
}

fn lock(config: &Config) -> Result<File> {
    let dir = dir(config);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let lock = File::create(dir.join("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn save<T: Serialize>(config: &Config, name: &str, value: &T) -> Result<()> {
    users::replace(&dir(config).join(format!("{name}.json")), &serde_json::to_vec(value)?)
}

fn members(config: &Config) -> Result<Members> {
    users::read(&dir(config).join("members.json"))
}

fn contact(config: &Config, id: &str) -> Contact {
    // A damaged file is replaced by the next report.
    users::read(&dir(config).join(format!("{id}.json"))).unwrap_or_else(|e| {
        warn!("{e:#}");
        Contact::default()
    })
}

/// The ones that still work.
pub fn links(config: &Config) -> Result<Links> {
    let mut all: Links = users::read(&dir(config).join("links.json"))?;
    let users = users::load(config)?;
    all.retain(|_, l| l.left > 0 && Utc::now() < l.until() && (!l.person || users.get(&l.by).is_some_and(|u| u.role == Role::Admin)));
    Ok(all)
}

/// Returns the code for a link that `count` computers can use.
pub fn new_link(config: &Config, count: u32, by: &str, person: bool) -> Result<String> {
    ensure!((1..=MAX_COMPUTERS as u32).contains(&count), "a link is for 1 to {MAX_COMPUTERS} computers");
    let _lock = lock(config)?;
    let mut all = links(config)?;
    ensure!(all.len() < MAX_LINKS, "there are too many open links. Take some back first");
    let code = base32(&random_bytes::<20>());
    all.insert(Sessions::key(&code), Link { by: by.into(), person, left: count, made: Utc::now() });
    save(config, "links", &all)?;
    Ok(code)
}

/// Take a link back. See `Sessions::id`.
pub fn drop_link(config: &Config, id: &str) -> Result<()> {
    let _lock = lock(config)?;
    let mut all = links(config)?;
    let before = all.len();
    all.retain(|k, _| Sessions::id(k) != id);
    ensure!(all.len() < before, "this link was used already or has ended");
    save(config, "links", &all)
}

/// What the other computer needs besides the code: the address and, if cbr made the certificate
/// itself, its fingerprint. None while the dashboard cannot be opened from other computers.
pub fn door(config: &Config) -> Result<Option<(String, Option<String>)>> {
    let Some(address) = https::address(config) else { return Ok(None) };
    // Others are renewed from time to time, and are checked in the usual way.
    let own = config.web.certificate.is_none();
    let print = own.then(|| https::identity(config).map(|i| i.fingerprint.replace(' ', "").to_lowercase())).transpose()?;
    Ok(Some((address, print)))
}

pub fn link(address: &str, code: &str, print: Option<&str>) -> String {
    format!("{address}#join={code}{}", print.map(|p| format!(".{p}")).unwrap_or_default())
}

/// What a computer sends to join.
#[derive(Serialize, Deserialize)]
pub struct Joining {
    code: String,
    name: String,
    /// Its key, if it had joined before.
    before: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Joined {
    name: String,
    key: String,
}

impl Joined {
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Let a computer in. None if the code is wrong, used or too old. Also says who made the link.
pub fn admit(config: &Config, form: &Joining) -> Result<Option<(Joined, String)>> {
    let code = Sessions::key(form.code.trim());
    // First, so that strangers change nothing here.
    if !links(config)?.contains_key(&code) {
        return Ok(None);
    }
    let _lock = lock(config)?;
    let mut open = links(config)?;
    let Some(link) = open.get_mut(&code) else { return Ok(None) };
    link.left -= 1;
    let by = link.by.clone();
    let mut all = members(config)?;
    let before = form.before.as_ref().map(|k| Sessions::key(k));
    let known = all.iter().find(|(_, m)| Some(&m.key) == before.as_ref()).map(|(id, m)| (id.clone(), m.name.clone()));
    ensure!(known.is_some() || all.len() < MAX_COMPUTERS, "there are too many computers");
    let key = base32(&random_bytes::<32>());
    let (id, name) = known.unwrap_or_else(|| {
        let wanted = Some(plain(&form.name, 60)).filter(|n| !n.is_empty()).unwrap_or_else(|| "computer".into());
        let free = |n: &String| !all.values().any(|m| m.name.eq_ignore_ascii_case(n));
        let name = std::iter::once(wanted.clone()).chain((2..).map(|i| format!("{wanted}-{i}"))).find(free).expect("endless");
        (hex::encode(random_bytes::<8>()), name)
    });
    all.insert(id.clone(), Member { name: name.clone(), key: Sessions::key(&key), joined: Utc::now() });
    save(config, &id, &Contact { seen: Some(Utc::now()), ..contact(config, &id) })?;
    // Before the computer: better a lost link than one that works too often.
    save(config, "links", &open)?;
    save(config, "members", &all)?;
    Ok(Some((Joined { name, key }, by)))
}

/// Take a report. Returns the jobs to start there; None if the computer is not (or no longer) known.
pub fn receive(config: &Config, key: &str, report: &[u8]) -> Result<Option<BTreeSet<String>>> {
    let key = Sessions::key(key);
    let find = || -> Result<Option<String>> { Ok(members(config)?.into_iter().find(|(_, m)| m.key == key).map(|(id, _)| id)) };
    if find()?.is_none() {
        return Ok(None);
    }
    let mut report: Report = serde_json::from_slice(report).context("the report cannot be read")?;
    report.tidy();
    let _lock = lock(config)?;
    let Some(id) = find()? else { return Ok(None) }; // removed meanwhile
    let mut c = contact(config, &id);
    let mut start = std::mem::take(&mut c.start);
    if !report.may_start {
        start.clear();
    }
    (c.seen, c.report) = (Some(Utc::now()), Some(report));
    save(config, &id, &c)?;
    Ok(Some(start))
}

/// Ask a computer to start one of its jobs with its next report.
pub fn start(config: &Config, id: &str, job: &str) -> Result<String> {
    let _lock = lock(config)?;
    let name = members(config)?.get(id).context("there is no such computer")?.name.clone();
    let mut c = contact(config, id);
    let report = c.report.as_ref().context("this computer has not reported yet")?;
    ensure!(report.may_start, "{name} does not let the central computer start backups");
    let state = report.jobs.iter().find(|j| j.name == job).with_context(|| format!("{name} has no job '{job}'"))?;
    ensure!(!state.running, "'{job}' is already running");
    c.start.insert(job.into());
    save(config, id, &c)?;
    Ok(name)
}

/// Forget a computer, by its id or name. It cannot report any more.
pub fn remove(config: &Config, which: &str) -> Result<String> {
    let _lock = lock(config)?;
    let mut all = members(config)?;
    let id = all.iter().find(|(id, m)| *id == which || m.name.eq_ignore_ascii_case(which)).map(|(id, _)| id.clone());
    let id = id.with_context(|| format!("there is no computer '{which}'"))?;
    let gone = all.remove(&id).context("there is no such computer")?;
    save(config, "members", &all)?;
    let _ = std::fs::remove_file(dir(config).join(format!("{id}.json")));
    Ok(gone.name)
}

/// After so many hours without a report, a computer counts as silent.
fn patience(config: &Config) -> Duration {
    // "Never tell" still leaves something to show in the list.
    Duration::hours(match config.computers.silent_hours { None => 2, Some(0) => 24, Some(h) => h.min(24 * 365).into() })
}

/// All computers that joined: the ones with problems first, then by name.
pub fn list(config: &Config) -> Result<Vec<Computer>> {
    let mut all: Vec<Computer> = members(config)?.into_iter().map(|(id, m)| {
        let c = contact(config, &id);
        let seen = c.seen.unwrap_or(m.joined);
        let state = match &c.report {
            _ if Utc::now() - seen > patience(config) => "silent",
            Some(r) => r.state(),
            None => "never",
        };
        let outdated = c.report.as_ref().is_some_and(|r| older(&r.version, env!("CARGO_PKG_VERSION")));
        Computer { id, name: m.name, joined: m.joined, seen, state, starting: c.start, outdated, report: c.report }
    }).collect();
    let rank = |c: &Computer| ["silent", "failed", "warning", "never", "success"].iter().position(|s| *s == c.state);
    all.sort_by_key(|c| (rank(c), c.name.to_lowercase()));
    Ok(all)
}

/// What people have not been told yet. `awake`: since when this computer could take reports.
fn news(config: &Config, awake: DateTime<Utc>) -> Result<Vec<String>> {
    if members(config)?.is_empty() {
        return Ok(Vec::new());
    }
    let _lock = lock(config)?;
    let mut out = Vec::new();
    for (id, m) in members(config)? {
        let mut c = contact(config, &id);
        let seen = c.seen.unwrap_or(m.joined);
        let mut changed = false;
        let silent = Utc::now() - seen.max(awake) > patience(config);
        if silent && !c.told_silent && config.computers.silent_hours != Some(0) {
            out.push(format!("{}: no contact since {}. Is it on, and does cbr run there?", m.name, seen.with_timezone(&Local).format("%Y-%m-%d %H:%M")));
            (c.told_silent, changed) = (true, true);
        } else if c.told_silent && Utc::now() - seen <= patience(config) {
            out.push(format!("{}: reports again", m.name));
            (c.told_silent, changed) = (false, true);
        }
        let failures = c.report.as_ref().map(Report::failures).unwrap_or_default();
        // One that runs or is tried again has not ended yet: do not tell twice about it.
        let open = |name: &String| c.report.iter().flat_map(|r| &r.jobs).any(|j| j.name == *name && (j.running || j.again));
        let told: BTreeSet<String> = failures.iter().map(|(n, _)| n.clone()).chain(c.told.iter().filter(|n| open(n)).cloned()).collect();
        if config.computers.failures.unwrap_or(true) {
            out.extend(failures.into_iter().filter(|(n, _)| !c.told.contains(n)).map(|(_, text)| format!("{}: {text}", m.name)));
        }
        if told != c.told {
            (c.told, changed) = (told, true);
        }
        if changed {
            save(config, &id, &c)?;
        }
    }
    Ok(out)
}

// ---- a computer that reports ---------------------------------------------

/// Where this computer reports to. The file holds its key, so it is private.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Central {
    pub address: String,
    /// Fingerprint of its certificate. None: checked in the usual way.
    print: Option<String>,
    key: String,
    /// The name this computer has there.
    pub name: String,
    /// It may start the jobs of this computer.
    pub may_start: bool,
}

fn central_file(config: &Config) -> PathBuf {
    config.general.state_dir.join("central.json")
}

pub fn central(config: &Config) -> Result<Option<Central>> {
    let c: Central = users::read(&central_file(config))?;
    Ok((!c.address.is_empty()).then_some(c))
}

/// Address, code and fingerprint of a link.
fn parse(link: &str) -> Result<(Url, String, Option<String>)> {
    let wrong = "this is not a link to join. Copy all of it, in quotes";
    let mut url = Url::parse(link.trim()).context(wrong)?;
    let secret = url.fragment().and_then(|f| f.strip_prefix("join=")).context(wrong)?.to_string();
    let (code, print) = match secret.split_once('.') {
        Some((c, p)) => (c.to_string(), Some(p.to_lowercase())),
        None => (secret, None),
    };
    ensure!(!code.is_empty() && print.as_ref().is_none_or(|p| p.len() == 64 && p.bytes().all(|b| b.is_ascii_hexdigit())), wrong);
    let here = url.host_str().is_some_and(|h| h == "localhost" || h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()));
    if !(url.scheme() == "https" || url.scheme() == "http" && here) {
        bail!("the link must start with https://");
    }
    url.set_fragment(None);
    url.set_query(None);
    Ok((url, code, print))
}

/// Accepts one certificate only, whatever name and dates it has: the link came with its fingerprint.
#[derive(Debug)]
struct Only {
    print: String,
    crypto: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Only {
    fn verify_server_cert(&self, certificate: &rustls::pki_types::CertificateDer, _: &[rustls::pki_types::CertificateDer], _: &rustls::pki_types::ServerName, _: &[u8], _: rustls::pki_types::UnixTime) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if https::fingerprint(certificate).replace(' ', "").eq_ignore_ascii_case(&self.print) {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    // That it also has the key of the certificate is always checked.
    fn verify_tls12_signature(&self, message: &[u8], certificate: &rustls::pki_types::CertificateDer, signed: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, certificate, signed, &self.crypto.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], certificate: &rustls::pki_types::CertificateDer, signed: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, certificate, signed, &self.crypto.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.crypto.signature_verification_algorithms.supported_schemes()
    }
}

fn client(print: Option<&str>) -> Result<reqwest::Client> {
    // No redirects: the key is for this one address.
    let mut b = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).redirect(reqwest::redirect::Policy::none());
    if let Some(print) = print {
        #[allow(deprecated)] // the other providers need a C compiler
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(crypto.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Only { print: print.into(), crypto }))
            .with_no_client_auth();
        b = b.use_preconfigured_tls(tls);
    }
    Ok(b.build()?)
}

/// Send something to the central computer.
async fn post(address: &str, print: Option<&str>, path: &str, key: Option<&str>, body: Vec<u8>) -> Result<reqwest::Response> {
    let mut req = client(print)?.post(Url::parse(address)?.join(path)?).header("X-CBR", "1").header("Content-Type", "application/json").body(body);
    if let Some(key) = key {
        req = req.bearer_auth(key);
    }
    let res = req.send().await.with_context(|| {
        format!("no connection to {address}. Is that computer on, does its firewall allow it, and does it still have the same certificate?")
    })?;
    if res.status().is_success() {
        return Ok(res);
    }
    let status = res.status();
    let said = res.json::<serde_json::Value>().await.ok().and_then(|v| v["error"].as_str().map(|e| plain(e, 300)));
    match said {
        Some(e) => bail!("{address} answered: {e}"),
        None if status == StatusCode::NOT_FOUND => bail!("{address} needs cbr 0.16 or newer"),
        None => bail!("{address} answered {status}"),
    }
}

/// Report to the central computer of this link from now on.
pub async fn join(config: &Config, link: &str, may_start: bool) -> Result<Central> {
    let (url, code, print) = parse(link)?;
    ensure!(!links(config)?.contains_key(&Sessions::key(&code)), "this link was made on this computer. Use it on another one");
    let before = central(config)?.filter(|c| c.address == url.as_str()).map(|c| c.key);
    let form = Joining { code, name: crate::repo::hostname(), before };
    let res = post(url.as_str(), print.as_deref(), "api/fleet/join", None, serde_json::to_vec(&form)?).await?;
    let joined: Joined = res.json().await.context("the answer cannot be read")?;
    let central = Central { address: url.into(), print, key: joined.key, name: plain(&joined.name, 80), may_start };
    std::fs::create_dir_all(&config.general.state_dir)?;
    users::replace(&central_file(config), &serde_json::to_vec_pretty(&central)?)?;
    Ok(central)
}

/// Stop reporting. False if this computer did not report to any.
pub fn leave(config: &Config) -> Result<bool> {
    match std::fs::remove_file(central_file(config)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).context("removing the key for the central computer"),
    }
}

/// Send a report. Returns the jobs that the central computer wants to start.
pub async fn tell(central: &Central, mut report: Report) -> Result<BTreeSet<String>> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default)]
        start: BTreeSet<String>,
    }
    report.may_start = central.may_start;
    let res = post(&central.address, central.print.as_deref(), "api/fleet/report", Some(&central.key), serde_json::to_vec(&report)?).await?;
    let reply: Reply = res.json().await.context("the answer cannot be read")?;
    Ok(if central.may_start { reply.start } else { BTreeSet::new() })
}

// ---- in the daemon --------------------------------------------------------

/// Reports to the central computer, and watches over the ones that report to this one.
pub async fn run(runner: Arc<JobRunner>, stop: watch::Receiver<bool>) {
    tokio::join!(reporting(&runner, stop.clone()), watching(&runner, stop));
}

/// False when cbr ends.
async fn pause(stop: &mut watch::Receiver<bool>, time: std::time::Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(time) => !*stop.borrow(),
        _ = stop.changed() => false,
    }
}

async fn reporting(runner: &Arc<JobRunner>, mut stop: watch::Receiver<bool>) {
    type Seen = (Option<(SystemTime, u64)>, HashSet<String>);
    let mut last: Option<(Instant, Seen)> = None;
    let mut trouble = false;
    loop {
        let config = runner.config();
        let running: HashSet<String> = runner.running().into_keys().filter(|n| !n.starts_with(DRILL_PREFIX)).collect();
        let history = std::fs::metadata(scheduler::history_path(&config)).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        let now = (history, running);
        // At once when a job starts or ends; otherwise only to say "still here".
        let due = last.as_ref().is_none_or(|(at, seen)| at.elapsed() >= EVERY || !trouble && *seen != now);
        match central(&config) {
            Ok(Some(c)) if due => {
                let (settings, active) = (config.clone(), now.1.clone());
                let made = tokio::task::spawn_blocking(move || anyhow::Ok(report(&settings, &scheduler::read_history(&settings, usize::MAX)?, &active)));
                let sent = async { tell(&c, made.await??).await };
                let sent = tokio::select! {
                    r = sent => r,
                    _ = stop.changed() => return,
                };
                last = Some((Instant::now(), now));
                match sent {
                    Ok(jobs) => {
                        if std::mem::take(&mut trouble) {
                            info!("reports to {} work again", c.address);
                        }
                        jobs.into_iter().for_each(|job| start_for(runner, &config, &c, job));
                    }
                    // Once, not every minute.
                    Err(e) if !std::mem::replace(&mut trouble, true) => warn!("could not report to the central computer: {e:#}"),
                    Err(_) => {}
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => last = None,
            Err(e) if !std::mem::replace(&mut trouble, true) => warn!("{e:#}"),
            Err(_) => {}
        }
        if !pause(&mut stop, TICK).await {
            return;
        }
    }
}

/// Start one of the own jobs because someone at the central computer wants it.
fn start_for(runner: &Arc<JobRunner>, config: &Arc<Config>, central: &Central, job: String) {
    let known = config.jobs.contains_key(&job);
    let (settings, entry) = (config.clone(), audit::Entry::new("central computer", &central.address, "start a backup", &job, known));
    tokio::task::spawn_blocking(move || audit::note(&settings, entry));
    if known {
        info!("job '{job}': started by the central computer");
        let runner = runner.clone();
        tokio::spawn(async move { runner.run(&job).await });
    }
}

async fn watching(runner: &Arc<JobRunner>, mut stop: watch::Receiver<bool>) {
    // While this computer was off or asleep, nobody could report.
    let (mut awake, mut last) = (Utc::now(), Utc::now());
    while pause(&mut stop, EVERY).await {
        if Utc::now() - last > Duration::minutes(5) {
            awake = Utc::now();
        }
        last = Utc::now();
        let config = runner.config();
        let settings = config.clone();
        match tokio::task::spawn_blocking(move || news(&settings, awake)).await.unwrap_or_else(|e| Err(e.into())) {
            Ok(news) if news.is_empty() => {}
            Ok(news) => {
                news.iter().for_each(|n| info!("{n}"));
                let title = match news.as_slice() {
                    [one] => one.chars().take(150).collect(),
                    many => format!("Backups on other computers: {} messages", many.len()),
                };
                notify::tell(&config, "computers", &title, &news.join("\n")).await;
            }
            Err(e) => warn!("could not look after the other computers: {e:#}"),
        }
    }
}

/// For Prometheus.
pub fn metrics(config: &Config) -> String {
    use std::fmt::Write;
    let Ok(all) = list(config) else { return String::new() };
    let mut out = String::new();
    if all.is_empty() {
        return out;
    }
    let label = |c: &Computer| c.name.replace('\\', "\\\\").replace('"', "\\\"");
    out.push_str("# HELP cbr_computer_last_seen_timestamp_seconds When another computer last reported\n# TYPE cbr_computer_last_seen_timestamp_seconds gauge\n");
    for c in &all {
        let _ = writeln!(out, "cbr_computer_last_seen_timestamp_seconds{{computer=\"{}\"}} {}", label(c), c.seen.timestamp());
    }
    out.push_str("# HELP cbr_computer_failures Jobs and checks that failed last time on another computer\n# TYPE cbr_computer_failures gauge\n");
    for c in &all {
        let _ = writeln!(out, "cbr_computer_failures{{computer=\"{}\"}} {}", label(c), c.report.as_ref().map_or(0, |r| r.failures().len()));
    }
    out
}

/// Short numbers for every page of the dashboard.
pub fn summary(config: &Config) -> serde_json::Value {
    let all = list(config).unwrap_or_default();
    let bad = all.iter().filter(|c| ["silent", "failed"].contains(&c.state)).count();
    json!({ "count": all.len(), "bad": bad })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.general.state_dir = tmp.path().join("state");
        (tmp, c)
    }

    fn enter(c: &Config, code: &str, name: &str, before: Option<&str>) -> Option<Joined> {
        admit(c, &Joining { code: code.into(), name: name.into(), before: before.map(Into::into) }).unwrap().map(|j| j.0)
    }

    fn send(c: &Config, key: &str, status: Status, again: bool) -> BTreeSet<String> {
        let job = JobState { name: "docs".into(), status: Some(status), again, message: Some("disk\nfull".into()), ..Default::default() };
        let r = Report { may_start: true, jobs: vec![job], address: Some("javascript:alert(1)".into()), ..Default::default() };
        receive(c, key, &serde_json::to_vec(&r).unwrap()).unwrap().unwrap()
    }

    #[test]
    fn a_link_lets_in_as_many_computers_as_it_says() {
        let (_tmp, c) = place();
        let code = new_link(&c, 2, "me", false).unwrap();
        assert!(enter(&c, "wrong", "a", None).is_none());
        let first = enter(&c, &code, "web\u{1b}[1m", None).unwrap();
        assert_eq!(first.name, "web [1m");
        // The same computer again keeps its place, but gets a new key.
        let again = enter(&c, &code, "other", Some(&first.key)).unwrap();
        assert_eq!((again.name.as_str(), list(&c).unwrap().len()), ("web [1m", 1));
        assert!(receive(&c, &first.key, b"{}").unwrap().is_none(), "the old key");
        assert!(receive(&c, &again.key, b"{}").unwrap().is_some());
        assert!(enter(&c, &code, "b", None).is_none(), "used up");

        let code = new_link(&c, 9, "me", false).unwrap();
        enter(&c, &code, "WEB [1m", None).unwrap();
        assert!(list(&c).unwrap().iter().any(|x| x.name == "WEB [1m-2"), "names differ");
        drop_link(&c, Sessions::id(&Sessions::key(&code))).unwrap();
        assert!(enter(&c, &code, "b", None).is_none(), "taken back");
        assert!(new_link(&c, 0, "me", false).is_err());

        let code = new_link(&c, 1, "ann", true).unwrap();
        assert!(enter(&c, &code, "b", None).is_none(), "ann is no administrator");

        remove(&c, "web [1m").unwrap();
        assert!(receive(&c, &again.key, b"{}").unwrap().is_none());
        assert!(remove(&c, "web [1m").is_err());
    }

    #[test]
    fn tells_each_thing_once() {
        let (_tmp, mut c) = place();
        let long_ago = Utc::now() - Duration::days(9);
        let code = new_link(&c, 1, "me", false).unwrap();
        let key = enter(&c, &code, "web", None).unwrap().key;
        assert!(news(&c, long_ago).unwrap().is_empty());
        send(&c, &key, Status::Failed, true);
        assert!(news(&c, long_ago).unwrap().is_empty(), "it is tried again");
        send(&c, &key, Status::Failed, false);
        assert_eq!(news(&c, long_ago).unwrap(), ["web: backup of docs failed: disk full"]);
        assert!(news(&c, long_ago).unwrap().is_empty());
        send(&c, &key, Status::Failed, true);
        send(&c, &key, Status::Failed, false);
        assert!(news(&c, long_ago).unwrap().is_empty(), "still the same");
        send(&c, &key, Status::Success, false);
        assert!(news(&c, long_ago).unwrap().is_empty());
        send(&c, &key, Status::Failed, false);
        assert_eq!(news(&c, long_ago).unwrap().len(), 1, "failed anew");

        let id = list(&c).unwrap()[0].id.clone();
        save(&c, &id, &Contact { seen: Some(Utc::now() - Duration::hours(3)), ..contact(&c, &id) }).unwrap();
        assert!(news(&c, Utc::now()).unwrap().is_empty(), "this computer only just woke up");
        assert_eq!(list(&c).unwrap()[0].state, "silent");
        c.computers.silent_hours = Some(0);
        assert!(news(&c, long_ago).unwrap().is_empty());
        c.computers.silent_hours = None;
        assert!(news(&c, long_ago).unwrap()[0].contains("no contact since"));
        assert!(news(&c, long_ago).unwrap().is_empty());
        send(&c, &key, Status::Failed, false);
        assert_eq!(news(&c, long_ago).unwrap(), ["web: reports again"]);
    }

    #[test]
    fn versions_and_late_backups() {
        assert!(older("0.9.1", "0.16.0") && older("0.16.0", "0.16.1"));
        assert!(!older("0.16.0", "0.16.0") && !older("1.0.0", "0.16.0") && !older("", "0.16.0") && !older("x", "0.16.0"));

        let (_tmp, c) = place();
        let code = new_link(&c, 1, "me", false).unwrap();
        let key = enter(&c, &code, "web", None).unwrap().key;
        let job = JobState { name: "docs".into(), status: Some(Status::Success), late: true, ..Default::default() };
        let r = Report { version: "0.1.0".into(), jobs: vec![job], ..Default::default() };
        receive(&c, &key, &serde_json::to_vec(&r).unwrap()).unwrap().unwrap();
        let web = &list(&c).unwrap()[0];
        assert!(web.outdated && web.state == "failed", "{web:?}");
        assert_eq!(news(&c, Utc::now()).unwrap(), ["web: docs has no recent backup"]);
        let (subject, text) = notify::report(&c, &[], 7);
        assert!(subject.contains("need help") || subject.contains("to fix"), "{subject}");
        assert!(text.contains("web, 1 job(s), no backup yet, cbr 0.1.0 (old)") && text.contains("docs has no recent backup"), "{text}");
    }

    #[test]
    fn starts_only_jobs_that_are_there() {
        let (_tmp, c) = place();
        let code = new_link(&c, 1, "me", false).unwrap();
        let key = enter(&c, &code, "web", None).unwrap().key;
        let id = list(&c).unwrap()[0].id.clone();
        assert!(start(&c, &id, "docs").is_err(), "no report yet");
        assert!(send(&c, &key, Status::Success, false).is_empty());
        assert_eq!(list(&c).unwrap()[0].report.as_ref().unwrap().address, None, "not a link to a page");
        assert!(start(&c, &id, "nope").is_err());
        assert_eq!(start(&c, &id, "docs").unwrap(), "web");
        assert_eq!(send(&c, &key, Status::Success, false), BTreeSet::from(["docs".to_string()]));
        assert!(send(&c, &key, Status::Success, false).is_empty(), "only once");
        start(&c, &id, "docs").unwrap();
        assert!(receive(&c, &key, b"{}").unwrap().unwrap().is_empty(), "it does not want that any more");
        assert!(start(&c, &id, "docs").is_err());
        assert!(receive(&c, &key, b"nonsense").is_err());
    }

    #[test]
    fn links() {
        let print = "ab".repeat(32);
        let (url, code, p) = parse(&link("https://a.example:8485/", "CODE", Some(&print))).unwrap();
        assert_eq!((url.as_str(), code.as_str(), p.as_deref()), ("https://a.example:8485/", "CODE", Some(print.as_str())));
        assert_eq!(parse("https://a.example/cbr/#join=CODE").unwrap().2, None);
        assert!(parse("http://127.0.0.1:8484/#join=CODE").is_ok());
        for bad in ["http://a.example/#join=CODE", "https://a.example/", "https://a.example/#join=", "https://a.example/#join=CODE.12", "CODE", "https://a.example/#invite=CODE"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}

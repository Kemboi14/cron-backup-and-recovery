//! Configuration file handling (TOML).

use crate::backup::Extra;
use crate::database::DatabaseConfig;
use crate::hypervisor::{HypervConfig, ProxmoxConfig, VsphereConfig};
use crate::image::{DiskConfig, MachineConfig};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub repositories: BTreeMap<String, RepoConfig>,
    #[serde(default)]
    pub jobs: BTreeMap<String, JobConfig>,
    #[serde(default)]
    pub web: WebConfig,
    /// Alerts about the other computers that report to this one.
    #[serde(default)]
    pub computers: ComputersConfig,
    pub backint: Option<BackintConfig>,
    /// Mail server for alerts and reports.
    pub email: Option<EmailConfig>,
    /// The file this was loaded from.
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

/// Used when SAP HANA calls cbr through its Backint interface.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct BackintConfig {
    pub repository: String,
}

impl JobConfig {
    /// Everything in the job that is not a file or folder.
    pub fn extras(&self) -> Vec<Extra> {
        let databases = self.databases.iter().map(|d| Extra::Database(Box::new(d.clone())));
        let disks = self.disks.iter().cloned().map(Extra::Disk);
        let machines = self.machines.iter().cloned().map(Extra::Machine);
        let vsphere = self.vsphere.iter().cloned().map(Extra::Vsphere);
        let hyperv = self.hyperv.iter().cloned().map(Extra::Hyperv);
        let proxmox = self.proxmox.iter().cloned().map(Extra::Proxmox);
        databases.chain(disks).chain(machines).chain(vsphere).chain(hyperv).chain(proxmox).collect()
    }
}

/// Web dashboard served by `cbr daemon`.
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    /// Address to listen on, e.g. "127.0.0.1:8484". Unset = dashboard off
    /// (unless `cbr daemon --web` is used).
    pub listen: Option<String>,
    /// Also serve it encrypted on this address, for other computers, e.g. "0.0.0.0:8485".
    /// Needs a token or people who can sign in. See `cbr https`.
    pub https_listen: Option<String>,
    /// Certificate chain and key (PEM) for it. Unset = cbr makes its own.
    pub certificate: Option<PathBuf>,
    pub certificate_key: Option<PathBuf>,
    /// Access token (may be `${ENV_VAR}`). Required when listening on a non-loopback address.
    pub token: Option<String>,
    /// Allow changing the settings and restoring files from the dashboard. Whoever has the
    /// token can then read and write files as the user that runs cbr. Needs a token.
    #[serde(default)]
    pub manage: bool,
    /// People (see `cbr user`) must set up two-step sign-in before they can do anything.
    #[serde(default)]
    pub require_two_step: bool,
    /// How many days people can stay signed in if they choose to. 0 = not offered. Default: 30.
    pub stay_signed_in_days: Option<u32>,
    /// Offer "Create an account" on the sign-in page. An administrator must approve each one.
    /// Default: true.
    pub sign_up: Option<bool>,
    /// Only people with a mail address at one of these domains can create an account, e.g.
    /// "example.com". They get a code by mail and need no approval. Needs `[email]`.
    #[serde(default)]
    pub sign_up_domains: Vec<String>,
    /// What they may do: "viewer" (default), "operator" or "restorer".
    pub sign_up_role: Option<crate::users::Role>,
}

impl WebConfig {
    pub fn stay_days(&self) -> u32 {
        self.stay_signed_in_days.unwrap_or(30)
    }
}

/// `[computers]`: alerts of the central computer. See `cbr computers`.
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct ComputersConfig {
    /// Tell when a computer has not reported for so many hours. 0 = never. Default: 2.
    pub silent_hours: Option<u32>,
    /// Tell when a backup fails on one of them. Default: true.
    pub failures: Option<bool>,
}

/// `[email]`: send job results and reports by e-mail.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct EmailConfig {
    pub server: String,
    /// Default: 587, or 465 with `security = "tls"`, or 25 with "none".
    pub port: Option<u16>,
    #[serde(default)]
    pub security: MailSecurity,
    pub username: Option<String>,
    /// May be `${ENV_VAR}` or `${file:PATH}`.
    pub password: Option<String>,
    pub from: String,
    pub to: Vec<String>,
    /// Which job results are mailed.
    #[serde(default = "problems_only")]
    pub on: WebhookOn,
    /// When to send a summary of all jobs (cron expression). Unset = never.
    pub report_schedule: Option<String>,
}

fn problems_only() -> WebhookOn {
    WebhookOn::Problems
}

#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MailSecurity {
    /// Connect in plain text, then switch to TLS before anything is sent.
    #[default]
    Starttls,
    Tls,
    /// No encryption: only for a mail server on this computer or a trusted network.
    None,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct General {
    /// Where job history and other local state is stored.
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    /// Default webhook notified after every job run (overridable per job).
    #[serde(default)]
    pub webhook_url: Option<String>,
    /// Number of parallel uploads / downloads.
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    /// How long an operation waits for another one to release a repository.
    #[serde(default = "default_lock_wait")]
    pub lock_wait_secs: u64,
    /// When to call webhooks (overridable per job).
    #[serde(default)]
    pub webhook_on: WebhookOn,
    /// Where restore drills put the restored files for a moment. Default: in `state_dir`.
    pub drill_dir: Option<PathBuf>,
}

/// Which job results are sent to the webhook.
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WebhookOn {
    #[default]
    Always,
    /// Only runs that end with a warning or fail.
    Problems,
}

impl Default for General {
    fn default() -> Self {
        Self {
            state_dir: default_state_dir(),
            webhook_url: None,
            concurrency: default_concurrency(),
            lock_wait_secs: default_lock_wait(),
            webhook_on: WebhookOn::default(),
            drill_dir: None,
        }
    }
}

fn default_concurrency() -> usize {
    8
}

fn default_lock_wait() -> u64 {
    600
}

fn default_state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CBR_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("cbr");
    }
    if cfg!(windows) {
        let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("ProgramData"));
        return PathBuf::from(base.unwrap_or_else(|| "C:\\ProgramData".into())).join("cbr");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/state/cbr");
    }
    PathBuf::from("/var/lib/cbr")
}

/// A backup repository: where backup data is stored.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    /// Storage backend: s3, fs, azblob, gcs, b2, sftp, webdav, ftp, ...
    pub backend: String,
    /// Backend specific options (bucket, region, endpoint, root, ...).
    /// Values may reference environment variables as `${NAME}`.
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    /// Repository password (prefer `password_env` or `password_file`).
    pub password: Option<String>,
    /// Name of an environment variable holding the password.
    pub password_env: Option<String>,
    /// File whose first line is the password.
    pub password_file: Option<PathBuf>,
    /// Average upload rate limit in KiB per second.
    pub upload_limit_kib: Option<u64>,
    /// When the daemon verifies this repository (cron expression). Unset = never.
    pub check_schedule: Option<String>,
    /// Share of the stored data to download and verify in each scheduled check, 0-100.
    pub check_data_percent: Option<u8>,
    /// The storage refuses to delete or change data for some time (object lock). This only
    /// tells `cbr ready`; the lock itself is set at the provider.
    #[serde(default)]
    pub immutable: bool,
}

/// A backup job: what to back up, where, and when.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    pub repository: String,
    #[serde(default)]
    pub sources: Vec<PathBuf>,
    /// Databases to back up with their own tools.
    #[serde(default)]
    pub databases: Vec<DatabaseConfig>,
    /// Images of whole disks.
    #[serde(default)]
    pub disks: Vec<DiskConfig>,
    /// Virtual machines managed by libvirt.
    #[serde(default)]
    pub machines: Vec<MachineConfig>,
    /// Virtual machines of a VMware vCenter or ESXi host.
    #[serde(default)]
    pub vsphere: Vec<VsphereConfig>,
    /// Virtual machines of the Hyper-V on this computer.
    #[serde(default)]
    pub hyperv: Vec<HypervConfig>,
    /// Virtual machines and containers of the Proxmox VE node this runs on.
    #[serde(default)]
    pub proxmox: Vec<ProxmoxConfig>,
    /// Cron expression, e.g. "0 2 * * *" (5 fields), "0 0 2 * * *" (6 fields) or "@daily".
    pub schedule: Option<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub retention: Option<Retention>,
    /// Remove unreferenced data after applying retention.
    #[serde(default)]
    pub prune: bool,
    /// Replicate snapshots of this job to other repositories (backup copy / 3-2-1).
    #[serde(default)]
    pub copy_to: Vec<String>,
    /// Do not cross filesystem boundaries while scanning sources.
    #[serde(default)]
    pub one_file_system: bool,
    /// Linux: back up all disks of this computer below the sources, but no network shares, containers
    /// and file systems of the kernel.
    #[serde(default)]
    pub local_only: bool,
    /// Windows: read from a shadow copy, so that files in use can be backed up.
    #[serde(default)]
    pub vss: bool,
    /// Shell command run before the backup; a failure aborts the job.
    pub pre_command: Option<String>,
    /// Shell command run after the job (gets CBR_JOB, CBR_STATUS, CBR_SNAPSHOT).
    pub post_command: Option<String>,
    /// Stop a pre/post command that runs longer than this. Unset = no limit.
    pub hook_timeout_secs: Option<u64>,
    /// When the daemon starts, run the job right away if a scheduled run was missed.
    #[serde(default)]
    pub catch_up: bool,
    /// How often the daemon tries a scheduled run again after it failed. Default: 0.
    #[serde(default)]
    pub retries: u32,
    /// Minutes to wait before each of these tries. Default: 10.
    pub retry_wait_minutes: Option<u32>,
    /// Tell when the newest backup is older than this, whatever the reason. Unset or 0 = never.
    pub max_age_hours: Option<u32>,
    pub webhook_url: Option<String>,
    pub webhook_on: Option<WebhookOn>,
    /// When the daemon tests a restore of the newest backup (cron expression). Unset = never.
    pub drill_schedule: Option<String>,
    /// Restore only matching paths in a drill, for jobs too big to restore in full.
    #[serde(default)]
    pub drill_include: Vec<String>,
    /// Test the restore from this repository, e.g. the offsite copy. Default: `repository`.
    pub drill_repository: Option<String>,
    /// Shell command that tests the restored files in CBR_DRILL_DIR; a failure fails the drill.
    pub drill_command: Option<String>,
    /// Keep switched-off copies of the VMware machines on another server.
    #[serde(default)]
    pub replicate: Vec<crate::vsphere::ReplicateConfig>,
    /// Start machines from their backup in a drill and see whether they come up.
    #[serde(default)]
    pub boot_test: Vec<crate::boot::BootTest>,
    /// Warn when a backup looks like the work of ransomware, and keep older ones. Default: yes.
    pub ransomware_check: Option<bool>,
}

/// Grandfather-father-son retention policy.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Retention {
    pub keep_last: Option<usize>,
    pub keep_hourly: Option<usize>,
    pub keep_daily: Option<usize>,
    pub keep_weekly: Option<usize>,
    pub keep_monthly: Option<usize>,
    pub keep_yearly: Option<usize>,
}

impl Retention {
    pub fn is_empty(&self) -> bool {
        [
            self.keep_last,
            self.keep_hourly,
            self.keep_daily,
            self.keep_weekly,
            self.keep_monthly,
            self.keep_yearly,
        ]
        .iter()
        .all(|v| v.unwrap_or(0) == 0)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config file {}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        // The service gets this from its unit; `sudo cbr user add` must find the same folder.
        let system = path == Path::new("/etc/cbr/cbr.toml") && std::env::var_os("CBR_STATE_DIR").is_none();
        if system && cfg.general.state_dir == default_state_dir() {
            cfg.general.state_dir = "/var/lib/cbr".into();
        }
        cfg.validate()?;
        cfg.file = Some(path.to_path_buf());
        Ok(cfg)
    }

    /// Default config location: $CBR_CONFIG, /etc/cbr/cbr.toml or ~/.config/cbr/cbr.toml.
    /// Windows: %ProgramData%\cbr\cbr.toml or %APPDATA%\cbr\cbr.toml.
    pub fn default_path() -> PathBuf {
        let (system, user) = if cfg!(windows) {
            let data = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
            (PathBuf::from(data).join("cbr").join("cbr.toml"), std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("cbr").join("cbr.toml")))
        } else {
            (PathBuf::from("/etc/cbr/cbr.toml"), std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/cbr/cbr.toml")))
        };
        if let Some(user) = user {
            if user.exists() || !system.exists() {
                return user;
            }
        }
        system
    }

    pub fn validate(&self) -> Result<()> {
        if self.general.drill_dir.as_ref().is_some_and(|d| d.is_relative()) {
            bail!("[general] drill_dir must be an absolute path");
        }
        if self.general.concurrency == 0 {
            bail!("[general] concurrency must be at least 1");
        }
        for (name, repo) in &self.repositories {
            if let Some(expr) = &repo.check_schedule {
                crate::scheduler::parse_schedule(expr)
                    .with_context(|| format!("repository '{name}' has an invalid check_schedule"))?;
            }
            if repo.check_data_percent.is_some_and(|p| p > 100) {
                bail!("repository '{name}': check_data_percent must be between 0 and 100");
            }
        }
        if let Some(mail) = &self.email {
            crate::notify::check(mail).context("[email]")?;
        }
        crate::domains::check(self).context("[web]")?;
        if self.web.manage && self.web.token.is_none() {
            bail!("[web] manage = true needs a token");
        }
        if self.web.stay_days() > 365 {
            bail!("[web] stay_signed_in_days must be between 0 and 365");
        }
        if let Some(b) = &self.backint {
            if !self.repositories.contains_key(&b.repository) {
                bail!("[backint] references unknown repository '{}'", b.repository);
            }
        }
        for (name, job) in &self.jobs {
            if name.starts_with(crate::backint::JOB_PREFIX) {
                bail!("job name '{name}' is reserved for SAP HANA");
            }
            if name.starts_with(crate::scheduler::CHECK_PREFIX) {
                bail!("job name '{name}' is reserved for repository checks");
            }
            if name.starts_with(crate::scheduler::RESTORE_PREFIX) {
                bail!("job name '{name}' is reserved for restores");
            }
            if name.starts_with(crate::drill::DRILL_PREFIX) {
                bail!("job name '{name}' is reserved for restore drills");
            }
            if let Some(expr) = &job.drill_schedule {
                crate::scheduler::parse_schedule(expr)
                    .with_context(|| format!("job '{name}' has an invalid drill_schedule"))?;
            }
            crate::backup::build_globset(&job.drill_include)
                .with_context(|| format!("job '{name}' has an invalid drill_include"))?;
            for r in &job.replicate {
                r.validate().with_context(|| format!("job '{name}'"))?;
                if job.vsphere.is_empty() {
                    bail!("job '{name}': `replicate` needs VMware machines in the job");
                }
            }
            for t in &job.boot_test {
                t.validate().with_context(|| format!("job '{name}'"))?;
            }
            if let Some(r) = &job.drill_repository {
                if *r != job.repository && !job.copy_to.contains(r) {
                    bail!("job '{name}': drill_repository '{r}' must be its repository or one of its copies");
                }
            }
            if !self.repositories.contains_key(&job.repository) {
                bail!("job '{name}' references unknown repository '{}'", job.repository);
            }
            for target in &job.copy_to {
                if !self.repositories.contains_key(target) {
                    bail!("job '{name}' copies to unknown repository '{target}'");
                }
                if target == &job.repository {
                    bail!("job '{name}' cannot copy to its own repository");
                }
            }
            if job.sources.is_empty() && job.extras().is_empty() {
                bail!("job '{name}' has no sources, databases, disks or machines");
            }
            let mut dumps = std::collections::HashSet::new();
            for extra in job.extras() {
                extra.validate().with_context(|| format!("job '{name}'"))?;
                if !dumps.insert(extra.repo_path()) {
                    bail!("job '{name}' backs up '{}' twice; give them different names", extra.label());
                }
            }
            if job.vss && !cfg!(windows) {
                bail!("job '{name}': `vss` works only on Windows");
            }
            if let Some(expr) = &job.schedule {
                crate::scheduler::parse_schedule(expr)
                    .with_context(|| format!("job '{name}' has an invalid schedule"))?;
            }
            crate::backup::build_globset(&job.exclude)
                .with_context(|| format!("job '{name}' has an invalid exclude"))?;
        }
        Ok(())
    }

    /// Problems that do not stop cbr from working but are probably mistakes.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, job) in &self.jobs {
            for src in &job.sources {
                if src.is_relative() {
                    out.push(format!(
                        "job '{name}': source '{}' is relative and depends on the working directory",
                        src.display()
                    ));
                } else if !src.exists() {
                    out.push(format!("job '{name}': source '{}' does not exist", src.display()));
                }
            }
            if job.prune && job.retention.as_ref().is_none_or(Retention::is_empty) {
                out.push(format!("job '{name}': `prune` has no effect without a retention policy"));
            }
            if job.schedule.as_deref().is_some_and(crate::scheduler::restricts_both_days) {
                out.push(format!(
                    "job '{name}': the schedule sets both a day of month and a weekday; cbr runs \
                     only when both match, unlike classic cron, which runs when either does"
                ));
            }
        }
        out
    }

    /// Look up a repository by name. A name that is not configured but looks like
    /// a path (contains '/') is treated as a local filesystem repository.
    pub fn repository(&self, name: &str) -> Result<RepoConfig> {
        if let Some(r) = self.repositories.get(name) {
            return Ok(r.clone());
        }
        if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
            let mut options = BTreeMap::new();
            options.insert("root".to_string(), name.to_string());
            return Ok(RepoConfig {
                backend: "fs".into(),
                options,
                ..Default::default()
            });
        }
        bail!("unknown repository '{name}' (not in config and not a path)")
    }

    /// The settings for the vCenter or ESXi host that a saved machine came from.
    pub fn vsphere_of(&self, saved: &crate::guest::Saved) -> Option<&VsphereConfig> {
        self.jobs.values().flat_map(|j| &j.vsphere).find(|v| saved.path.starts_with(&format!("{}/", v.repo_path())))
    }

    pub fn job(&self, name: &str) -> Result<&JobConfig> {
        self.jobs
            .get(name)
            .with_context(|| format!("unknown job '{name}'"))
    }
}

impl RepoConfig {
    /// Resolve the password from config, environment or file. `None` means "ask".
    pub fn resolve_password(&self) -> Result<Option<String>> {
        if let Some(p) = &self.password {
            return Ok(Some(expand_env(p)?));
        }
        if let Some(var) = &self.password_env {
            let v = std::env::var(var)
                .with_context(|| format!("environment variable {var} is not set"))?;
            return Ok(Some(v));
        }
        if let Some(file) = &self.password_file {
            let text = std::fs::read_to_string(file)
                .with_context(|| format!("reading password file {}", file.display()))?;
            return Ok(Some(text.lines().next().unwrap_or("").to_string()));
        }
        if let Ok(v) = std::env::var("CBR_PASSWORD") {
            return Ok(Some(v));
        }
        Ok(None)
    }

    /// Backend options with `${VAR}` references expanded.
    pub fn expanded_options(&self) -> Result<BTreeMap<String, String>> {
        self.options
            .iter()
            .map(|(k, v)| Ok((k.clone(), expand_env(v)?)))
            .collect()
    }
}

/// `${file:PATH}` in a value stands for the content of that file.
pub const FILE_REF: &str = "file:";

/// Replace `${NAME}` with the value of environment variable NAME, and `${file:PATH}` with the
/// content of a file.
pub fn expand_env(input: &str) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .with_context(|| format!("unterminated ${{ in '{input}'"))?;
        let name = &after[..end];
        if let Some(path) = name.strip_prefix(FILE_REF) {
            let text = std::fs::read_to_string(path).with_context(|| format!("reading the secret in {path}"))?;
            out.push_str(text.trim_end_matches(['\r', '\n']));
        } else {
            let value = std::env::var(name)
                .with_context(|| format!("environment variable {name} is not set"))?;
            out.push_str(&value);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_env_vars() {
        std::env::set_var("CBR_TEST_BUCKET", "bucket-1");
        assert_eq!(expand_env("s3://${CBR_TEST_BUCKET}/x").unwrap(), "s3://bucket-1/x");
        assert_eq!(expand_env("plain").unwrap(), "plain");
        assert!(expand_env("${CBR_TEST_MISSING_VAR}").is_err());
    }

    #[test]
    fn parses_example_config() {
        let text = include_str!("../examples/cbr.toml");
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.validate().unwrap();
        assert!(cfg.jobs.contains_key("home"));
    }
}

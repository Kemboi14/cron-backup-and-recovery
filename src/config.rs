//! Configuration file handling (TOML).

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
}

/// Web dashboard served by `cbr daemon`.
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    /// Address to listen on, e.g. "127.0.0.1:8484". Unset = dashboard off
    /// (unless `cbr daemon --web` is used).
    pub listen: Option<String>,
    /// Access token (may be `${ENV_VAR}`). Required when listening on a non-loopback address.
    pub token: Option<String>,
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
}

impl Default for General {
    fn default() -> Self {
        Self {
            state_dir: default_state_dir(),
            webhook_url: None,
            concurrency: default_concurrency(),
        }
    }
}

fn default_concurrency() -> usize {
    8
}

fn default_state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CBR_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(dir) = std::env::var("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("cbr");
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
}

/// A backup job: what to back up, where, and when.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    pub repository: String,
    pub sources: Vec<PathBuf>,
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
    /// Shell command run before the backup; a failure aborts the job.
    pub pre_command: Option<String>,
    /// Shell command run after the job (gets CBR_JOB, CBR_STATUS, CBR_SNAPSHOT).
    pub post_command: Option<String>,
    pub webhook_url: Option<String>,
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
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Default config location: $CBR_CONFIG, /etc/cbr/cbr.toml or ~/.config/cbr/cbr.toml.
    pub fn default_path() -> PathBuf {
        let system = PathBuf::from("/etc/cbr/cbr.toml");
        if let Ok(home) = std::env::var("HOME") {
            let user = PathBuf::from(home).join(".config/cbr/cbr.toml");
            if user.exists() || !system.exists() {
                return user;
            }
        }
        system
    }

    pub fn validate(&self) -> Result<()> {
        for (name, job) in &self.jobs {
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
            if job.sources.is_empty() {
                bail!("job '{name}' has no sources");
            }
            if let Some(expr) = &job.schedule {
                crate::scheduler::parse_schedule(expr)
                    .with_context(|| format!("job '{name}' has an invalid schedule"))?;
            }
        }
        Ok(())
    }

    /// Look up a repository by name. A name that is not configured but looks like
    /// a path (contains '/') is treated as a local filesystem repository.
    pub fn repository(&self, name: &str) -> Result<RepoConfig> {
        if let Some(r) = self.repositories.get(name) {
            return Ok(r.clone());
        }
        if name.contains('/') {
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

/// Replace `${NAME}` with the value of environment variable NAME.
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
        let value = std::env::var(name)
            .with_context(|| format!("environment variable {name} is not set"))?;
        out.push_str(&value);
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

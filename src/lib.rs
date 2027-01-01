//! Cron Backup and Recovery (cbr): scheduled, deduplicated, compressed and encrypted
//! backups to S3 and many other storage backends.

pub mod alarm;
pub mod audit;
pub mod awake;
pub mod backint;
pub mod backup;
pub mod boot;
pub mod browse;
pub mod config;
pub mod copy;
pub mod crypto;
pub mod database;
pub mod disk;
pub mod domains;
pub mod dotfiles;
pub mod mounts;
pub mod server;
pub mod drill;
pub mod fleet;
pub mod guest;
pub mod https;
pub mod hypervisor;
pub mod image;
pub mod kit;
pub mod late;
pub mod maintenance;
pub mod meta;
pub mod model;
pub mod notify;
pub mod providers;
pub mod readiness;
pub mod repo;
pub mod restore;
pub mod retention;
pub mod scheduler;
pub mod setup;
pub mod sftp;
pub mod storage;
pub mod undelete;
pub mod users;
pub mod vsphere;
pub mod web;
mod vma;
mod walk;
mod xfs;
#[cfg(windows)]
mod windows;

use anyhow::{bail, Result};
use config::Config;
use repo::Repo;
use std::io::IsTerminal;

/// Open a configured repository, asking for the password on a terminal if needed.
pub async fn open_repo(config: &Config, name: &str, interactive: bool) -> Result<Repo> {
    let rc = config.repository(name)?;
    let op = storage::build_operator(&rc)?;
    let meta = Repo::read_meta(&op).await?;
    let password = if meta.encryption.is_some() {
        match rc.resolve_password()? {
            Some(p) => Some(p),
            None if interactive && std::io::stdin().is_terminal() => Some(
                rpassword::prompt_password(format!("Password for repository '{name}': "))?,
            ),
            None => bail!(
                "repository '{name}' is encrypted: set password_env or password_file in the \
                 config, or the CBR_PASSWORD environment variable"
            ),
        }
    } else {
        None
    };
    let mut repo = Repo::open(name, op, password.as_deref(), config.general.concurrency).await?;
    repo.lock_wait = std::time::Duration::from_secs(config.general.lock_wait_secs);
    repo.limit_uploads(rc.upload_limit_kib);
    Ok(repo)
}

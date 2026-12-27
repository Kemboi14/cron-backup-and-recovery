//! Storage backends, powered by Apache OpenDAL.

use crate::config::RepoConfig;
use anyhow::{Context, Result};
use opendal::layers::{RetryLayer, TimeoutLayer};
use opendal::{ErrorKind, Operator, Scheme};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

/// Directory inside local repositories that holds files while they are being written.
pub const TMP_DIR: &str = ".tmp";

/// Backends compiled into this binary: (name, description).
pub const BACKENDS: &[(&str, &str)] = &[
    ("fs", "Local disk, NAS mount, USB drive (alias: local)"),
    ("s3", "Amazon S3 and S3-compatible: MinIO, Wasabi, Cloudflare R2, Ceph, DigitalOcean Spaces, Backblaze S3, Hetzner, Scaleway ... (aliases: minio, wasabi, r2, ceph, spaces)"),
    ("azblob", "Azure Blob Storage"),
    ("azdls", "Azure Data Lake Storage Gen2"),
    ("azfile", "Azure Files"),
    ("gcs", "Google Cloud Storage"),
    ("b2", "Backblaze B2 (native API)"),
    ("oss", "Alibaba Cloud OSS"),
    ("cos", "Tencent Cloud COS"),
    ("obs", "Huawei Cloud OBS"),
    ("swift", "OpenStack Swift"),
    ("webdav", "WebDAV: Nextcloud, ownCloud, Synology, ..."),
    ("webhdfs", "Hadoop WebHDFS"),
    ("ftp", "FTP / FTPS"),
    ("sftp", "SFTP over SSH (uses the system ssh client)"),
    ("dropbox", "Dropbox"),
    ("gdrive", "Google Drive"),
    ("onedrive", "Microsoft OneDrive"),
    ("pcloud", "pCloud"),
    ("koofr", "Koofr"),
    ("yandex_disk", "Yandex Disk"),
    ("seafile", "Seafile"),
    ("upyun", "UpYun"),
    ("memory", "In-memory (testing only)"),
];

fn canonical_scheme(name: &str) -> &str {
    match name {
        "local" | "file" | "filesystem" | "disk" => "fs",
        "minio" | "wasabi" | "r2" | "ceph" | "spaces" | "s3-compatible" | "aws" => "s3",
        "azure" => "azblob",
        "google" => "gcs",
        "backblaze" => "b2",
        other => other,
    }
}

/// Whether the backend stores files in a folder of this system.
pub fn is_local(backend: &str) -> bool {
    matches!(canonical_scheme(&backend.to_lowercase()), "fs" | "memory")
}

/// Check a repository's backend name and options without touching the backend.
pub fn check_config(cfg: &RepoConfig) -> Result<()> {
    let lower = cfg.backend.to_lowercase();
    let name = canonical_scheme(&lower);
    let scheme =
        Scheme::from_str(name).with_context(|| format!("unknown backend '{}'", cfg.backend))?;
    let options = cfg.expanded_options()?;
    if name == "fs" {
        // Building this operator would create the directory.
        options.get("root").context("the fs backend needs a 'root' option")?;
        return Ok(());
    }
    if name == "sftp" {
        return crate::sftp::operator(&options).map(|_| ());
    }
    if name == "s3" && !options.contains_key("region") {
        return Operator::via_iter(scheme, options.into_iter().chain([("region".into(), "us-east-1".into())]))
            .map(|_| ())
            .context("invalid backend options");
    }
    Operator::via_iter(scheme, options).map(|_| ()).context("invalid backend options")
}

/// Write one file.
///
/// On a Windows disk seen from WSL (`/mnt/c`), a finished write can report `NotFound`: the
/// file is renamed into place, and then its size is asked for through the handle opened
/// under the old name. So look at what is stored before calling it a failure.
pub async fn put(op: &Operator, path: &str, data: Vec<u8>) -> opendal::Result<()> {
    if op.info().scheme() != Scheme::Fs {
        return op.write(path, data).await.map(|_| ());
    }
    let data = opendal::Buffer::from(data);
    match op.write(path, data.clone()).await {
        Err(e) if e.kind() == ErrorKind::NotFound => match op.read(path).await {
            Ok(stored) if stored.to_bytes() == data.to_bytes() => Ok(()),
            _ => Err(e),
        },
        other => other.map(|_| ()),
    }
}

/// Build a storage operator from a repository configuration.
pub fn build_operator(cfg: &RepoConfig) -> Result<Operator> {
    // Patient: a backup in the night should survive a short outage.
    build_with_retries(cfg, 6)
}

/// For someone who is waiting: a wrong address should fail within seconds.
pub fn build_impatient(cfg: &RepoConfig) -> Result<Operator> {
    build_with_retries(cfg, 1)
}

fn build_with_retries(cfg: &RepoConfig, retries: usize) -> Result<Operator> {
    let lower = cfg.backend.to_lowercase();
    let name = canonical_scheme(&lower);
    let scheme =
        Scheme::from_str(name).with_context(|| format!("unknown backend '{}'", cfg.backend))?;
    let mut options = cfg.expanded_options()?;
    if name == "fs" {
        let root = options
            .get("root")
            .context("the fs backend needs a 'root' option")?;
        std::fs::create_dir_all(root).with_context(|| format!("creating {root}"))?;
        // Write to a temporary file and rename it into place. Otherwise a crash could
        // leave a truncated chunk that later backups would treat as already stored.
        // A read-only repository (e.g. mounted read-only for a restore) has no use for it.
        let tmp = Path::new(root).join(TMP_DIR);
        if !options.contains_key("atomic_write_dir") && std::fs::create_dir_all(&tmp).is_ok() {
            options.insert("atomic_write_dir".into(), tmp.display().to_string());
        }
    }
    if name == "s3" && !options.contains_key("region") {
        // Most S3-compatible services ignore the region; AWS needs one.
        options.insert("region".into(), "us-east-1".into());
    }
    let built = if name == "sftp" {
        crate::sftp::operator(&options)
    } else {
        Operator::via_iter(scheme, options).map_err(anyhow::Error::from)
    };
    let op = built.with_context(|| {
        format!(
            "cannot set up backend '{}' (check its options; run `cbr backends` for the list)",
            cfg.backend
        )
    })?;
    Ok(op
        .layer(
            TimeoutLayer::new()
                .with_timeout(Duration::from_secs(300))
                .with_io_timeout(Duration::from_secs(120)),
        )
        .layer(RetryLayer::new().with_max_times(retries).with_jitter()))
}

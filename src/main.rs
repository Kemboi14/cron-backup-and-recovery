use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, TimeZone, Utc};
use clap::{Args, Parser, Subcommand};
use cron_backup_recovery::backup::{backup, BackupOptions};
use cron_backup_recovery::config::{Config, Retention};
use cron_backup_recovery::model::{NodeKind, Tree};
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::restore::{restore, RestoreOptions};
use cron_backup_recovery::scheduler::{self, Status};
use cron_backup_recovery::{copy, maintenance, open_repo, storage};
use humansize::{format_size, BINARY};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "cbr",
    version,
    about = "Cron Backup and Recovery: scheduled, deduplicated, encrypted backups to S3 and many other backends"
)]
struct Cli {
    /// Config file [default: /etc/cbr/cbr.toml or ~/.config/cbr/cbr.toml]
    #[arg(short, long, global = true, env = "CBR_CONFIG")]
    config: Option<PathBuf>,
    /// More logging (-v debug, -vv trace)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct RepoArg {
    /// Repository name from the config, or a local directory path
    #[arg(short, long)]
    repo: String,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new repository
    Init {
        #[command(flatten)]
        repo: RepoArg,
        /// Store data unencrypted (compression and dedup still apply)
        #[arg(long)]
        no_encryption: bool,
    },
    /// Run a configured job now: hooks, backup, retention, copies, notifications
    Run {
        /// Job name(s); `--all` runs every job
        jobs: Vec<String>,
        #[arg(long)]
        all: bool,
    },
    /// Back up paths ad hoc (no hooks, retention or copies)
    Backup {
        #[command(flatten)]
        repo: RepoArg,
        /// Files or directories to back up
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Name to group snapshots under (used for incrementals and retention)
        #[arg(long, default_value = "manual")]
        job: String,
        #[arg(short, long)]
        exclude: Vec<String>,
        #[arg(short, long)]
        tag: Vec<String>,
        #[arg(short = 'x', long)]
        one_file_system: bool,
    },
    /// List snapshots (restore points)
    Snapshots {
        #[command(flatten)]
        repo: RepoArg,
        #[arg(long)]
        job: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// List files in a snapshot
    Ls {
        #[command(flatten)]
        repo: RepoArg,
        /// Snapshot id (prefix) or `latest`
        snapshot: String,
        /// Only show paths starting with this prefix
        prefix: Option<String>,
    },
    /// Restore a snapshot, or some files from it
    Restore {
        #[command(flatten)]
        repo: RepoArg,
        /// Snapshot id (prefix) or `latest`
        snapshot: String,
        /// Restore into this directory (use `/` to restore to the original location)
        #[arg(short, long)]
        target: PathBuf,
        /// Only restore matching paths, e.g. 'home/alice/docs' or '**/*.pdf'
        #[arg(short, long)]
        include: Vec<String>,
        /// With `latest`: pick the latest snapshot of this job
        #[arg(long)]
        job: Option<String>,
        /// Do not replace existing files that differ
        #[arg(long)]
        no_overwrite: bool,
        /// Only show what would be restored
        #[arg(long)]
        dry_run: bool,
    },
    /// Show what changed between two snapshots
    Diff {
        #[command(flatten)]
        repo: RepoArg,
        from: String,
        to: String,
    },
    /// Apply a retention policy (delete old snapshots)
    Forget {
        #[command(flatten)]
        repo: RepoArg,
        /// Only snapshots of this job
        #[arg(long)]
        job: Option<String>,
        /// Delete specific snapshots instead of applying a policy
        #[arg(long = "snapshot")]
        snapshots: Vec<String>,
        #[arg(long)]
        keep_last: Option<usize>,
        #[arg(long)]
        keep_hourly: Option<usize>,
        #[arg(long)]
        keep_daily: Option<usize>,
        #[arg(long)]
        keep_weekly: Option<usize>,
        #[arg(long)]
        keep_monthly: Option<usize>,
        #[arg(long)]
        keep_yearly: Option<usize>,
        /// Run prune afterwards
        #[arg(long)]
        prune: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete data that no snapshot references
    Prune {
        #[command(flatten)]
        repo: RepoArg,
        #[arg(long)]
        dry_run: bool,
    },
    /// Verify repository integrity
    Check {
        #[command(flatten)]
        repo: RepoArg,
        /// Download and verify every chunk (slow, complete)
        #[arg(long)]
        read_data: bool,
    },
    /// Copy snapshots to another repository (backup copy / offsite replication)
    Copy {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        job: Option<String>,
    },
    /// Repository statistics
    Stats {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// List configured jobs and their next run
    Jobs,
    /// Run the scheduler: execute jobs on their cron schedules
    Daemon {
        /// Also serve the web dashboard on this address, e.g. 127.0.0.1:8484
        /// (default: `listen` from the [web] config section)
        #[arg(long)]
        web: Option<String>,
    },
    /// Show recent job runs
    History {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Change a repository's password
    ChangePassword {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Remove stale locks (or all locks with --all)
    Unlock {
        #[command(flatten)]
        repo: RepoArg,
        #[arg(long)]
        all: bool,
    },
    /// List supported storage backends
    Backends,
}

fn load_config(path: Option<&PathBuf>) -> Result<Config> {
    match path {
        Some(p) => Config::load(p),
        None => {
            let p = Config::default_path();
            if p.exists() {
                Config::load(&p)
            } else {
                Ok(Config::default())
            }
        }
    }
}

fn bytes(n: u64) -> String {
    format_size(n, BINARY)
}

fn local(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string()
}

fn ask_new_password(name: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        bail!("no password configured for '{name}' and no terminal to ask on (set CBR_PASSWORD)");
    }
    let a = rpassword::prompt_password(format!("New password for repository '{name}': "))?;
    let b = rpassword::prompt_password("Repeat password: ")?;
    if a != b {
        bail!("passwords do not match");
    }
    if a.is_empty() {
        bail!("empty password; use --no-encryption for an unencrypted repository");
    }
    Ok(a)
}

fn print_check(report: &maintenance::CheckReport) {
    println!(
        "{} snapshots, {} referenced chunks, {} stored chunks",
        report.snapshots, report.referenced_chunks, report.stored_chunks
    );
    if report.chunks_read > 0 {
        println!("{} chunks downloaded and verified", report.chunks_read);
    }
    for (snap, chunk) in report.missing.iter().take(20) {
        println!("MISSING chunk {chunk} (snapshot {snap})");
    }
    for chunk in report.damaged.iter().take(20) {
        println!("DAMAGED chunk {chunk}");
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let filter = match cli.verbose {
        0 => "info,opendal=warn,reqwest=warn,hyper=warn",
        1 => "debug,opendal=info,reqwest=info,hyper=info,rustls=info",
        _ => "trace",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CBR_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter)),
        )
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
    match real_main(cli).await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}

async fn real_main(cli: Cli) -> Result<i32> {
    let config = load_config(cli.config.as_ref())?;
    match cli.command {
        Command::Init { repo, no_encryption } => {
            let rc = config.repository(&repo.repo)?;
            let op = storage::build_operator(&rc)?;
            let password = if no_encryption {
                None
            } else {
                match rc.resolve_password()? {
                    Some(p) => Some(p),
                    None => Some(ask_new_password(&repo.repo)?),
                }
            };
            let r = Repo::init(&repo.repo, op, password.as_deref(), config.general.concurrency)
                .await?;
            println!(
                "created {} repository '{}' (id {})",
                if r.keys.is_encrypted() { "encrypted" } else { "unencrypted" },
                repo.repo,
                &r.meta.id[..8]
            );
            if r.keys.is_encrypted() {
                println!("keep the password safe: without it the backups cannot be restored");
            }
        }

        Command::Run { jobs, all } => {
            let names: Vec<String> = if all {
                config.jobs.keys().cloned().collect()
            } else {
                jobs
            };
            if names.is_empty() {
                bail!("name a job to run, or use --all");
            }
            let mut worst = Status::Success;
            for name in names {
                config.job(&name)?;
                let run = scheduler::run_job(&config, &name).await;
                println!(
                    "job '{}': {}{}",
                    name,
                    run.status,
                    run.snapshot
                        .as_ref()
                        .map(|s| format!(" (snapshot {})", &s[..8]))
                        .unwrap_or_default()
                );
                if let Some(st) = &run.stats {
                    println!(
                        "  {} files, {} total, {} unchanged; {} new chunks, {} uploaded",
                        st.files,
                        bytes(st.total_bytes),
                        st.unchanged_files,
                        st.new_chunks,
                        bytes(st.stored_bytes)
                    );
                }
                for m in &run.messages {
                    println!("  {m}");
                }
                if run.status == Status::Failed || (run.status == Status::Warning && worst == Status::Success) {
                    worst = run.status;
                }
            }
            return Ok(match worst {
                Status::Success => 0,
                Status::Warning => 3,
                Status::Failed => 1,
            });
        }

        Command::Backup { repo, paths, job, exclude, tag, one_file_system } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snap = backup(
                &r,
                &BackupOptions { job, sources: paths, exclude, tags: tag, one_file_system },
            )
            .await?;
            let st = &snap.stats;
            println!("snapshot {} saved", snap.short_id());
            println!(
                "  {} files, {} dirs, {} total ({} unchanged files skipped)",
                st.files,
                st.dirs,
                bytes(st.total_bytes),
                st.unchanged_files
            );
            println!(
                "  {} new chunks: {} raw, {} stored, in {:.1}s",
                st.new_chunks,
                bytes(st.new_bytes),
                bytes(st.stored_bytes),
                st.duration_secs
            );
            if st.errors > 0 {
                println!("  {} items could not be read (see warnings)", st.errors);
                return Ok(3);
            }
        }

        Command::Snapshots { repo, job, json } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snaps: Vec<_> = r
                .list_snapshots()
                .await?
                .into_iter()
                .filter(|s| job.as_ref().is_none_or(|j| &s.job == j))
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&snaps)?);
                return Ok(0);
            }
            println!(
                "{:<10} {:<20} {:<14} {:<16} {:>8} {:>11} {:>11}  paths",
                "ID", "TIME", "JOB", "HOST", "FILES", "SIZE", "ADDED"
            );
            for s in &snaps {
                println!(
                    "{:<10} {:<20} {:<14} {:<16} {:>8} {:>11} {:>11}  {}",
                    s.short_id(),
                    local(s.time),
                    s.job,
                    s.hostname,
                    s.stats.files,
                    bytes(s.stats.total_bytes),
                    bytes(s.stats.stored_bytes),
                    s.paths.join(", ")
                );
            }
            println!("{} snapshots", snaps.len());
        }

        Command::Ls { repo, snapshot, prefix } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snap = r.find_snapshot(&snapshot, None).await?;
            let tree = r.load_tree(&snap.id).await?;
            let prefix = prefix.map(|p| p.trim_start_matches('/').to_string());
            for n in tree.nodes {
                if let Some(p) = &prefix {
                    if !n.path.starts_with(p.as_str()) {
                        continue;
                    }
                }
                let kind = match n.kind {
                    NodeKind::File => '-',
                    NodeKind::Dir => 'd',
                    NodeKind::Symlink => 'l',
                };
                let time = Local
                    .timestamp_opt(n.mtime, 0)
                    .single()
                    .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                let link = n.link_target.map(|t| format!(" -> {t}")).unwrap_or_default();
                println!("{kind}{:04o} {:>10} {} /{}{}", n.mode, bytes(n.size), time, n.path, link);
            }
        }

        Command::Restore { repo, snapshot, target, include, job, no_overwrite, dry_run } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snap = r.find_snapshot(&snapshot, job.as_deref()).await?;
            println!(
                "restoring snapshot {} ({}, job '{}') to {}",
                snap.short_id(),
                local(snap.time),
                snap.job,
                target.display()
            );
            let st = restore(
                &r,
                &snap.id,
                &RestoreOptions { target, include, dry_run, overwrite: !no_overwrite },
            )
            .await?;
            println!(
                "{} {} files ({}), {} dirs, {} symlinks; {} skipped (already up to date), {} errors",
                if dry_run { "would restore" } else { "restored" },
                st.files,
                bytes(st.bytes),
                st.dirs,
                st.symlinks,
                st.skipped,
                st.errors
            );
            if st.errors > 0 {
                return Ok(3);
            }
        }

        Command::Diff { repo, from, to } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let a = r.find_snapshot(&from, None).await?;
            let b = r.find_snapshot(&to, None).await?;
            let index = |t: Tree| -> HashMap<String, _> {
                t.nodes.into_iter().map(|n| (n.path.clone(), n)).collect()
            };
            let ta = index(r.load_tree(&a.id).await?);
            let tb = index(r.load_tree(&b.id).await?);
            let mut lines = Vec::new();
            for (p, nb) in &tb {
                match ta.get(p) {
                    None => lines.push(format!("+ /{p}")),
                    Some(na) if na.kind != nb.kind || na.chunks != nb.chunks || na.link_target != nb.link_target => {
                        lines.push(format!("M /{p}"))
                    }
                    _ => {}
                }
            }
            for p in ta.keys() {
                if !tb.contains_key(p) {
                    lines.push(format!("- /{p}"));
                }
            }
            lines.sort_by(|x, y| x[2..].cmp(&y[2..]));
            for l in &lines {
                println!("{l}");
            }
            println!("{} changes between {} and {}", lines.len(), a.short_id(), b.short_id());
        }

        Command::Forget {
            repo,
            job,
            snapshots,
            keep_last,
            keep_hourly,
            keep_daily,
            keep_weekly,
            keep_monthly,
            keep_yearly,
            prune,
            dry_run,
        } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            if !snapshots.is_empty() {
                for spec in &snapshots {
                    let s = r.find_snapshot(spec, None).await?;
                    if dry_run {
                        println!("would remove {}", s.short_id());
                    } else {
                        r.delete_snapshot(&s.id).await?;
                        println!("removed {}", s.short_id());
                    }
                }
            } else {
                let policy = Retention {
                    keep_last,
                    keep_hourly,
                    keep_daily,
                    keep_weekly,
                    keep_monthly,
                    keep_yearly,
                };
                let policy = if policy.is_empty() {
                    // Fall back to the job's configured retention.
                    match job.as_ref().and_then(|j| config.jobs.get(j)).and_then(|j| j.retention.clone()) {
                        Some(p) => p,
                        None => bail!("give at least one --keep-* option (or --job with configured retention)"),
                    }
                } else {
                    policy
                };
                let decisions = maintenance::forget(&r, &policy, job.as_deref(), dry_run).await?;
                for d in &decisions {
                    println!(
                        "{} {:<10} {:<20} {:<14} {}",
                        if d.keep { "keep  " } else { "remove" },
                        d.snapshot.short_id(),
                        local(d.snapshot.time),
                        d.snapshot.job,
                        d.reasons.join(",")
                    );
                }
                let removed = decisions.iter().filter(|d| !d.keep).count();
                println!(
                    "{} {removed} of {} snapshots",
                    if dry_run { "would remove" } else { "removed" },
                    decisions.len()
                );
            }
            if prune {
                let rep = maintenance::prune(&r, dry_run).await?;
                println!("prune: {} unreferenced chunks removed", rep.removed_chunks);
            }
        }

        Command::Prune { repo, dry_run } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let rep = maintenance::prune(&r, dry_run).await?;
            println!(
                "{} chunks stored, {} referenced, {} {}",
                rep.total_chunks,
                rep.referenced_chunks,
                rep.removed_chunks,
                if dry_run { "would be removed" } else { "removed" }
            );
        }

        Command::Check { repo, read_data } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let rep = maintenance::check(&r, read_data).await?;
            print_check(&rep);
            if rep.ok() {
                println!("no errors found");
            } else {
                println!(
                    "repository has errors: {} missing, {} damaged chunks",
                    rep.missing.len(),
                    rep.damaged.len()
                );
                return Ok(1);
            }
        }

        Command::Copy { from, to, job } => {
            let src = open_repo(&config, &from, true).await?;
            let dst = open_repo(&config, &to, true).await?;
            let copied = copy::copy(&src, &dst, job.as_deref()).await?;
            println!("copied {} snapshot(s) from '{from}' to '{to}'", copied.len());
        }

        Command::Stats { repo } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snaps = r.list_snapshots().await?;
            let (chunks, stored) = r.data_usage().await?;
            let logical: u64 = snaps.iter().map(|s| s.stats.total_bytes).sum();
            println!("repository      {} ({})", r.name, &r.meta.id[..8]);
            println!("created         {}", local(r.meta.created));
            println!("encrypted       {}", if r.keys.is_encrypted() { "yes (XChaCha20-Poly1305, Argon2id)" } else { "no" });
            println!("snapshots       {}", snaps.len());
            println!("chunks          {chunks}");
            println!("stored size     {}", bytes(stored));
            println!("protected data  {} (sum of all snapshots)", bytes(logical));
            if stored > 0 {
                println!("space saving    {:.1}x (dedup + compression)", logical as f64 / stored as f64);
            }
        }

        Command::Jobs => {
            if config.jobs.is_empty() {
                println!("no jobs configured");
            }
            println!("{:<16} {:<14} {:<18} {:<22} sources", "JOB", "REPOSITORY", "SCHEDULE", "NEXT RUN");
            for (name, job) in &config.jobs {
                let next = match &job.schedule {
                    Some(s) => scheduler::next_run(s)?
                        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| "never".into()),
                    None => "manual".into(),
                };
                println!(
                    "{:<16} {:<14} {:<18} {:<22} {}",
                    name,
                    job.repository,
                    job.schedule.as_deref().unwrap_or("-"),
                    next,
                    job.sources.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
                );
            }
        }

        Command::Daemon { web } => {
            let web = web.or_else(|| config.web.listen.clone());
            scheduler::daemon(Arc::new(config), web).await?;
        }

        Command::History { limit } => {
            let runs = scheduler::read_history(&config, limit)?;
            println!("{:<20} {:<16} {:<8} {:>8} {:<10} {:>10}  messages", "STARTED", "JOB", "STATUS", "SECONDS", "SNAPSHOT", "UPLOADED");
            for run in runs {
                println!(
                    "{:<20} {:<16} {:<8} {:>8.1} {:<10} {:>10}  {}",
                    local(run.started),
                    run.job,
                    run.status,
                    (run.finished - run.started).num_milliseconds() as f64 / 1000.0,
                    run.snapshot.as_deref().map(|s| &s[..8]).unwrap_or("-"),
                    run.stats.as_ref().map(|s| bytes(s.stored_bytes)).unwrap_or_default(),
                    run.messages.join("; ")
                );
            }
        }

        Command::ChangePassword { repo } => {
            let mut r = open_repo(&config, &repo.repo, true).await?;
            let pw = ask_new_password(&repo.repo)?;
            r.change_password(&pw).await?;
            println!("password changed (update password_env/password_file for scheduled jobs)");
        }

        Command::Unlock { repo, all } => {
            let rc = config.repository(&repo.repo)?;
            let op = storage::build_operator(&rc).context("opening backend")?;
            // Locks are plaintext, so no password is needed.
            let r = Repo {
                name: repo.repo.clone(),
                op,
                keys: cron_backup_recovery::crypto::Keys::generate(false),
                meta: Repo::read_meta(&storage::build_operator(&rc)?).await?,
                concurrency: 1,
            };
            let n = r.remove_locks(all).await?;
            println!("removed {n} lock(s)");
        }

        Command::Backends => {
            for (name, desc) in storage::BACKENDS {
                println!("{name:<12} {desc}");
            }
        }
    }
    Ok(0)
}

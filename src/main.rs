use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, TimeZone, Utc};
use clap::{Args, Parser, Subcommand};
use cron_backup_recovery::users::{self, Role};
use cron_backup_recovery::audit;
use cron_backup_recovery::backint::{self, BackintArgs};
use cron_backup_recovery::backup::{backup, BackupOptions};
use cron_backup_recovery::config::{Config, Retention};
use cron_backup_recovery::model::{NodeKind, Tree};
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::restore::{restore, RestoreOptions};
use cron_backup_recovery::scheduler::{self, Status};
use cron_backup_recovery::drill::{self, DrillOptions};
use cron_backup_recovery::boot::{self, BootOptions};
use cron_backup_recovery::{fleet, guest};
use cron_backup_recovery::readiness::{self, Level};
use cron_backup_recovery::vsphere::{Login, Place};
use cron_backup_recovery::{copy, kit, maintenance, open_repo, storage};
use futures::StreamExt;
use humansize::{format_size, BINARY};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

#[derive(Parser)]
#[command(
    name = "cbr",
    version,
    about = "Cron Backup and Recovery: scheduled, deduplicated, encrypted backups to S3 and many other backends"
)]
struct Cli {
    /// Config file [default: /etc/cbr/cbr.toml or ~/.config/cbr/cbr.toml;
    /// on Windows %ProgramData%\cbr\cbr.toml or %APPDATA%\cbr\cbr.toml]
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

#[derive(Args)]
struct SnapshotArgs {
    #[command(flatten)]
    repo: RepoArg,
    /// Snapshot id (prefix) or `latest`
    snapshot: String,
    /// With `latest`: pick the latest snapshot of this job
    #[arg(long)]
    job: Option<String>,
    /// With `latest`: only backups of this computer, if several share the repository
    #[arg(long)]
    host: Option<String>,
}

#[derive(Subcommand)]
enum ComputersCommand {
    /// Make a link with which other computers can join
    Add {
        /// So many computers can use the link
        #[arg(long, default_value_t = 1)]
        count: u32,
    },
    /// Forget one. It cannot report any more
    Remove { name: String },
}

#[derive(Subcommand)]
enum UserCommand {
    /// List them
    List,
    /// Add someone. The password is asked for, or read from the input
    Add {
        name: String,
        #[arg(long, value_enum, default_value = "viewer")]
        role: Role,
    },
    /// Print a link with which one person can make an account, within 7 days
    Invite {
        #[arg(long, value_enum, default_value = "viewer")]
        role: Role,
    },
    /// Let someone in who made an account on the sign-in page
    Approve {
        name: String,
        #[arg(long, value_enum, default_value = "viewer")]
        role: Role,
    },
    /// Refuse someone who made an account on the sign-in page
    Decline { name: String },
    /// Change what someone may do
    Role {
        name: String,
        #[arg(value_enum)]
        role: Role,
    },
    /// Set a new password, which also signs this person out everywhere. The first time, this makes
    /// the administrator
    Password {
        /// Not needed if there is only one person
        name: Option<String>,
    },
    /// Switch two-step sign-in off for someone who lost the phone and the spare codes
    ResetTwoStep { name: String },
    /// Delete someone
    Remove { name: String },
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
        /// Windows: read from a shadow copy, so that files in use are included (needs administrator)
        #[arg(long)]
        vss: bool,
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
        /// With `latest`: only backups of this computer, if several share the repository
        #[arg(long)]
        host: Option<String>,
        /// Do not replace existing files that differ
        #[arg(long)]
        no_overwrite: bool,
        /// Only show what would be restored
        #[arg(long)]
        dry_run: bool,
        /// Read every restored file back from the disk and compare it
        #[arg(long)]
        verify: bool,
    },
    /// Write one file of a snapshot to standard output, e.g. to pipe a dump into a database
    Cat {
        #[command(flatten)]
        repo: RepoArg,
        /// Snapshot id (prefix) or `latest`
        snapshot: String,
        /// Path of the file, as printed by `cbr ls`
        path: String,
        /// With `latest`: pick the latest snapshot of this job
        #[arg(long)]
        job: Option<String>,
        /// With `latest`: only backups of this computer, if several share the repository
        #[arg(long)]
        host: Option<String>,
    },
    /// Create a new virtual machine from a backup, on VMware, Hyper-V or Proxmox. It stays
    /// switched off, and no existing machine is changed
    RestoreVm {
        #[command(flatten)]
        repo: RepoArg,
        /// Snapshot id (prefix) or `latest`
        snapshot: String,
        /// Name of the machine in the backup. Leave it out to list them
        machine: Option<String>,
        /// Name of the new machine [default: the old name]
        #[arg(long)]
        name: Option<String>,
        /// With `latest`: pick the latest snapshot of this job
        #[arg(long)]
        job: Option<String>,
        /// With `latest`: only backups of this computer, if several share the repository
        #[arg(long)]
        host: Option<String>,
        /// Proxmox: number of the new machine [default: the next free one]
        #[arg(long, value_parser = clap::value_parser!(u32).range(100..))]
        id: Option<u32>,
        /// Proxmox: storage for the disks [default: as before; needed for containers]
        #[arg(long)]
        storage: Option<String>,
        /// Proxmox: keep the network addresses (MAC). Only when the old machine is gone
        #[arg(long)]
        keep_mac: bool,
        /// Hyper-V: folder for the new machine, e.g. D:\VMs
        #[arg(long)]
        folder: Option<PathBuf>,
        /// VMware: restore to this vCenter or ESXi host [default: the one it came from]
        #[arg(long)]
        server: Option<String>,
        /// Account on that server. The password is asked for, or taken from CBR_VSPHERE_PASSWORD
        #[arg(long)]
        user: Option<String>,
        /// Certificate (PEM) that signed the one of the server
        #[arg(long)]
        ca_file: Option<PathBuf>,
        /// Accept any certificate; only in a network you trust
        #[arg(long)]
        insecure: bool,
        #[arg(long)]
        datacenter: Option<String>,
        #[arg(long)]
        datastore: Option<String>,
        /// Cluster or host to run on, or CLUSTER/POOL for a resource pool
        #[arg(long)]
        pool: Option<String>,
        /// Network for adapters whose own network does not exist there
        #[arg(long)]
        network: Option<String>,
    },
    /// Files inside the machines and disk images of a backup: list them, or copy them out with
    /// --target. Nothing is restored for that
    VmFiles {
        #[command(flatten)]
        from: SnapshotArgs,
        /// Name of the machine or disk image. Leave it out to list them
        machine: Option<String>,
        /// Volume and path, e.g. disk0-part2/etc/hosts. Leave it out to list the volumes
        path: Option<String>,
        /// Copy the file or folder into this folder
        #[arg(short, long)]
        target: Option<PathBuf>,
    },
    /// Instant recovery: start a machine straight from its backup, with QEMU on this computer.
    /// The backup stays as it is; what the machine writes is lost when it stops
    StartVm {
        #[command(flatten)]
        from: SnapshotArgs,
        /// Name of the machine or disk image
        machine: String,
        /// Memory in MiB
        #[arg(long, default_value_t = 2048, value_parser = clap::value_parser!(u32).range(16..))]
        memory: u32,
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..))]
        cpus: u32,
        /// How the disks are connected: sata, virtio, scsi or ide
        #[arg(long, default_value = "sata")]
        bus: String,
        /// UEFI firmware file, if it is not found by itself
        #[arg(long)]
        uefi: Option<PathBuf>,
        /// Give it a network. Not while the real machine runs: there would be two of it
        #[arg(long)]
        network: bool,
        /// Port for a VNC viewer on this computer
        #[arg(long, default_value_t = 5930)]
        vnc_port: u16,
        /// Only test it: save a picture of its screen to this PNG file, then stop
        #[arg(long)]
        screenshot: Option<PathBuf>,
        /// Seconds until the picture is taken
        #[arg(long, default_value_t = 60)]
        after: u64,
        /// Keep what the machine writes in this folder, and go on from there the next time
        #[arg(long, value_name = "FOLDER", conflicts_with = "screenshot")]
        keep: Option<PathBuf>,
        /// Do not start it: join the backup and the changes in --keep into complete disks there
        #[arg(long, requires = "keep")]
        merge: bool,
    },
    /// Offer the disks of a machine in a backup to other programs, read-only, over NBD
    ServeDisk {
        #[command(flatten)]
        from: SnapshotArgs,
        /// Name of the machine or disk image
        machine: String,
        /// Whoever can reach this address can read the disks
        #[arg(long, default_value = "127.0.0.1:10809")]
        listen: std::net::SocketAddr,
    },
    /// Show what changed between two snapshots
    Diff {
        #[command(flatten)]
        repo: RepoArg,
        from: String,
        to: String,
    },
    /// People who may sign in to the dashboard, each with a role
    #[command(subcommand)]
    User(UserCommand),
    /// Other computers whose backups are shown on this one: list them, or let one join
    Computers {
        #[command(subcommand)]
        what: Option<ComputersCommand>,
    },
    /// Show the backups of this computer on a central one too. Make the link there
    Join {
        /// From `cbr computers add` or "Add computers" in the dashboard. In quotes
        link: String,
        /// Only show them: the central computer cannot start backups here
        #[arg(long)]
        watch_only: bool,
    },
    /// Stop reporting to the central computer
    Leave,
    /// Show who signed in to the dashboard and what they changed, newest first
    Audit {
        /// Number of lines
        #[arg(short, long, default_value_t = 50)]
        number: usize,
        /// Check that no line was changed or removed
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Clear a ransomware alarm: the files of this backup are fine. Older backups were kept because
    /// of it, and retention may delete them again
    Trust {
        /// Snapshot id (prefix)
        snapshot: String,
        /// Only in this repository [default: in all that have it]
        #[arg(short, long)]
        repo: Option<String>,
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
        /// Download and verify a random share of the data, in percent
        #[arg(long, value_name = "PERCENT", conflicts_with = "read_data",
              value_parser = clap::value_parser!(u8).range(1..=100))]
        sample: Option<u8>,
        /// Verify every chunk and delete damaged ones, so the next backup uploads them
        /// again. Blocks other operations on the repository meanwhile
        #[arg(long)]
        repair: bool,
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
    /// Restore drill: restore the newest backup to a scratch folder, verify it, delete it again
    Drill {
        /// Job name(s); `--all` tests every job
        jobs: Vec<String>,
        #[arg(long)]
        all: bool,
        /// Restore from this repository, e.g. the offsite copy
        #[arg(long, value_name = "REPO")]
        from: Option<String>,
        /// Leave the restored files in place
        #[arg(long)]
        keep: bool,
    },
    /// Could I recover today? Checks backups, copies, drills and the recovery kit
    Ready {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Make a folder with everything needed to restore on a new computer
    RecoveryKit {
        /// New folder for the kit [default: cbr-recovery-HOST-DATE here]
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Also put the passwords and key files in it. Whoever has the kit can then read
        /// every backup: lock it away
        #[arg(long)]
        with_passwords: bool,
    },
    /// Put back the lost key file of a repository from a recovery kit
    RestoreKey {
        #[command(flatten)]
        repo: RepoArg,
        /// keys/REPO.json from the kit
        file: PathBuf,
    },
    /// Check the config file: syntax, schedules, variables, passwords and sources
    Validate,
    /// List configured jobs and their next run
    Jobs,
    /// Set up the dashboard for managing cbr: storage, jobs, alerts and restores in the browser
    Setup {
        /// Also add an administrator with this name. The password is asked for, or read from the
        /// input or CBR_NEW_PASSWORD
        #[arg(long)]
        admin: Option<String>,
    },
    /// Back up your dot files (.bashrc, .config, .ssh and so on) and the list of installed programs,
    /// to set up a new computer like this one. Adds a job called `dotfiles`
    Dotfiles {
        /// Repository from the config. Not needed if there is only one
        #[arg(short, long)]
        repo: Option<String>,
        /// Home folder. Default: yours, also with `sudo`
        #[arg(long)]
        home: Option<PathBuf>,
        /// When to run, as a cron expression
        #[arg(long, default_value = "@daily")]
        schedule: String,
    },
    /// Back up this whole Linux server, such as Red Hat or SUSE: all files on its own disks, its
    /// packages, and how its disks and network are set up. Adds a job called `server`
    Server {
        /// Repository from the config. Not needed if there is only one
        #[arg(short, long)]
        repo: Option<String>,
        /// When to run, as a cron expression. New jobs run every night at 2
        #[arg(long)]
        schedule: Option<String>,
    },
    /// The dashboard for other computers, encrypted: switch it on or off, and show the fingerprint
    /// that the desktop app asks to compare
    Https {
        /// Switch it on, on this address and port
        #[arg(long, num_args = 0..=1, default_missing_value = cron_backup_recovery::https::USUAL, value_name = "ADDRESS", conflicts_with = "off")]
        on: Option<String>,
        #[arg(long)]
        off: bool,
    },
    /// The address that opens the dashboard signed in, for the desktop app of the same user
    #[command(hide = true)]
    AppLink,
    /// Bring back a repository that was deleted in a bucket with versioning or object lock
    Undelete {
        #[command(flatten)]
        repo: RepoArg,
        /// Also undo changes made after this moment, e.g. "2026-12-24 18:00"
        #[arg(long)]
        before: Option<String>,
        /// Only list what would be put back
        #[arg(long)]
        dry_run: bool,
    },
    /// Summary of the last 7 days
    Report {
        /// Send it by e-mail instead of printing it
        #[arg(long)]
        send: bool,
    },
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
        /// Only runs of this job
        #[arg(long)]
        job: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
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
    /// Print a shell completion script, e.g. `cbr completions bash`
    Completions { shell: clap_complete::Shell },
}

fn print_saved(saved: &[guest::Saved]) {
    for s in saved {
        println!("  {}{}", s.name, if s.complete { "" } else { "  (INCOMPLETE: use an older snapshot)" });
    }
}

type Opened = (cron_backup_recovery::model::Snapshot, Vec<guest::Saved>, Tree, Arc<Repo>);

async fn open_snapshot(config: &Config, a: &SnapshotArgs) -> Result<Opened> {
    let r = Arc::new(open_repo(config, &a.repo.repo, true).await?);
    let snap = r.find_snapshot_of(&a.snapshot, a.job.as_deref(), a.host.as_deref()).await?;
    let tree = r.load_tree(&snap.id).await?;
    Ok((snap, guest::saved(&tree), tree, r))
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

/// For a person: asked for twice, or one line of the input in a script.
fn new_user_password(name: &str) -> Result<String> {
    if let Ok(p) = std::env::var("CBR_NEW_PASSWORD") {
        return Ok(p);
    }
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    let a = rpassword::prompt_password(format!("New password for {name}: "))?;
    if a != rpassword::prompt_password("Repeat password: ")? {
        bail!("passwords do not match");
    }
    Ok(a)
}

/// The one that is asked for, or the only one there is.
fn only_repository(config: &Config, asked: Option<String>) -> Result<String> {
    let known: Vec<&String> = config.repositories.keys().collect();
    Ok(match (asked, known.as_slice()) {
        (Some(r), _) => r,
        (None, [one]) => one.to_string(),
        (None, []) => bail!("there is no place for backups yet; add storage on the Setup page of the dashboard first"),
        (None, many) => bail!("say where to: -r {}", many.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(" or -r ")),
    })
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

/// A moment in local time.
fn parse_time(text: &str) -> Result<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Ok(t.with_timezone(&Utc));
    }
    let t = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
        .with_context(|| format!("'{text}' is not a time; write it like \"2026-12-24 18:00\""))?;
    let t = t.and_local_timezone(Local).earliest().context("this local time does not exist")?;
    Ok(t.with_timezone(&Utc))
}

/// Let `cbr ls ... | head` end quietly instead of with a "broken pipe" panic.
fn quiet_broken_pipe() {
    #[cfg(unix)]
    // SAFETY: restores the default signal action; no handler is installed.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

/// Check everything that can be checked without contacting a backend.
fn validate_config(config: &Config) -> i32 {
    let mut errors = 0;
    let mut check = |what: String, res: Result<()>| match res {
        Ok(()) => println!("ok       {what}"),
        Err(e) => {
            errors += 1;
            println!("ERROR    {what}: {e:#}");
        }
    };
    for (name, rc) in &config.repositories {
        check(format!("repository '{name}' ({})", rc.backend), {
            storage::check_config(rc).and_then(|()| rc.resolve_password().map(|_| ()))
        });
    }
    if let Some(token) = &config.web.token {
        check("web token".into(), cron_backup_recovery::config::expand_env(token).map(|_| ()));
    }
    if let Some(mail) = &config.email {
        check("e-mail".into(), cron_backup_recovery::config::expand_env(mail.password.as_deref().unwrap_or_default()).map(|_| ()));
    }
    for (name, job) in &config.jobs {
        // Sources, schedules and patterns were checked while loading.
        for v in &job.vsphere {
            check(format!("{} of job '{name}'", v.label()), cron_backup_recovery::config::expand_env(&v.password).map(|_| ()));
        }
        let url = job.webhook_url.as_ref().or(config.general.webhook_url.as_ref());
        let res = url.map(|u| cron_backup_recovery::config::expand_env(u).map(|_| ()));
        check(format!("job '{name}'"), res.unwrap_or(Ok(())));
    }
    for w in config.warnings() {
        println!("warning  {w}");
    }
    i32::from(errors > 0)
}

/// Exit code of several runs: the worst result.
fn exit_code(worst: Status) -> i32 {
    match worst {
        Status::Success => 0,
        Status::Warning => 3,
        Status::Failed => 1,
    }
}

fn worse(a: Status, b: Status) -> Status {
    if b as u8 > a as u8 { b } else { a }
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
    for chunk in report.unreadable.iter().take(20) {
        println!("UNREADABLE chunk {chunk} (download failed)");
    }
    for snap in &report.broken_snapshots {
        println!("BROKEN snapshot {snap} (remove it with `cbr forget --snapshot`)");
    }
}

/// SAP HANA calls cbr through a link named `hdbbackint`. `cbr backint` does the same.
fn backint_args() -> Option<BackintArgs> {
    let args: Vec<_> = std::env::args_os().collect();
    let linked = std::path::Path::new(args.first()?).file_stem()? == "hdbbackint";
    if linked {
        return Some(BackintArgs::parse_from(args));
    }
    (args.get(1)? == "backint").then(|| BackintArgs::parse_from(&args[1..]))
}

fn run_backint(args: &BackintArgs) -> Result<i32> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    Ok(if runtime.block_on(backint::run(args))? { 0 } else { 1 })
}

fn main() {
    let backint = backint_args();
    let cli = if backint.is_some() { Cli { config: None, verbose: 0, command: Command::Backends } } else { Cli::parse() };
    let filter = match cli.verbose {
        0 => "info,opendal=warn,reqwest=warn,hyper=warn,openssh_sftp_client=warn",
        1 => "debug,opendal=info,reqwest=info,hyper=info,rustls=info,openssh_sftp_client=info",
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
    let code = match backint.map_or_else(|| start(cli), |args| run_backint(&args)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn start(cli: Cli) -> Result<i32> {
    if let Command::Completions { shell } = cli.command {
        clap_complete::generate(shell, &mut <Cli as clap::CommandFactory>::command(), "cbr", &mut std::io::stdout());
        return Ok(0);
    }
    // `setup` makes the config file if there is none.
    let config = if matches!(cli.command, Command::Setup { .. }) { Config::default() } else { load_config(cli.config.as_ref())? };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(real_main(cli, config))
}

/// For the audit log.
fn whoami() -> String {
    let named = ["SUDO_USER", "USER", "USERNAME"].iter().find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()));
    named.unwrap_or_else(|| "unknown".into())
}

async fn real_main(cli: Cli, config: Config) -> Result<i32> {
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
                let progress = scheduler::JobProgress::default();
                let Some(run) = scheduler::run_job(&config, &name, &progress).await else {
                    println!("job '{name}': already running in another process");
                    worst = Status::Failed;
                    continue;
                };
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
                worst = worse(worst, run.status);
            }
            return Ok(exit_code(worst));
        }

        Command::Drill { jobs, all, from, keep } => {
            let names: Vec<String> = if all { config.jobs.keys().cloned().collect() } else { jobs };
            if names.is_empty() {
                bail!("name a job to test, or use --all");
            }
            let opts = DrillOptions { from, keep };
            let mut worst = Status::Success;
            for name in names {
                config.job(&name)?;
                let progress = scheduler::JobProgress::default();
                let Some(run) = drill::run(&config, &name, &opts, &progress).await else {
                    println!("restore drill of '{name}': already running");
                    worst = Status::Failed;
                    continue;
                };
                println!("restore drill of '{name}': {}", run.status);
                for m in &run.messages {
                    println!("  {m}");
                }
                worst = worse(worst, run.status);
            }
            return Ok(exit_code(worst));
        }

        Command::Ready { json } => {
            let findings = readiness::assess(&config, &scheduler::read_history(&config, usize::MAX)?, Utc::now());
            let worst = findings.iter().map(|f| f.level).max().unwrap_or(Level::Ok);
            quiet_broken_pipe();
            if json {
                println!("{}", serde_json::to_string_pretty(&findings)?);
            } else {
                for f in &findings {
                    let mark = match f.level {
                        Level::Ok => "ok      ",
                        Level::Advice => "improve ",
                        Level::Problem => "PROBLEM ",
                    };
                    println!("{mark} {}", f.title);
                    for d in &f.details {
                        println!("           - {d}");
                    }
                    if !f.fix.is_empty() {
                        println!("           > {}", f.fix);
                    }
                }
                println!(
                    "\n{}",
                    match worst {
                        Level::Ok => "Ready for an emergency.",
                        Level::Advice => "Recovery should work, but there is something to improve.",
                        Level::Problem => "NOT ready for an emergency: fix the problems first.",
                    }
                );
            }
            return Ok(match worst {
                Level::Ok => 0,
                Level::Advice => 3,
                Level::Problem => 1,
            });
        }

        Command::RecoveryKit { output, with_passwords } => {
            let made = kit::create(&config, &output.unwrap_or_else(kit::default_dir), with_passwords).await?;
            println!("recovery kit made in {}", made.dir.display());
            println!("print RECOVERY.txt, and keep the folder away from this computer, e.g. on a USB stick in a safe");
            if made.has_passwords {
                println!("IT CONTAINS THE PASSWORDS: whoever has it can read every backup");
            } else {
                println!("passwords are not in it, unless cbr.toml has them: keep those in a password manager");
            }
            for w in &made.warnings {
                println!("INCOMPLETE: {w}");
            }
            if !made.warnings.is_empty() {
                return Ok(3);
            }
        }

        Command::RestoreKey { repo, file } => {
            let password = match config.repository(&repo.repo)?.resolve_password()? {
                Some(p) => Some(p),
                None if std::io::stdin().is_terminal() => {
                    Some(rpassword::prompt_password(format!("Password for repository '{}': ", repo.repo))?)
                }
                None => None, // fine for an unencrypted repository
            };
            let n = kit::restore_key(&config, &repo.repo, &file, password.as_deref()).await?;
            println!("the key file of '{}' is back; {n} snapshots can be read", repo.repo);
        }

        Command::Backup { repo, paths, job, exclude, tag, one_file_system, vss } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snap = backup(
                &r,
                &BackupOptions { job, sources: paths, exclude, tags: tag, one_file_system, local_only: false, vss, extras: Vec::new(), watch: true, progress: None },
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
            quiet_broken_pipe();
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
                if let Some(alarm) = &s.alarm {
                    println!("           ALARM: {alarm}");
                }
            }
            println!("{} snapshots", snaps.len());
        }

        Command::Ls { repo, snapshot, prefix } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snap = r.find_snapshot(&snapshot, None).await?;
            let tree = r.load_tree(&snap.id).await?;
            quiet_broken_pipe();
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

        Command::Restore { repo, snapshot, target, include, job, host, no_overwrite, dry_run, verify } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snap = r.find_snapshot_of(&snapshot, job.as_deref(), host.as_deref()).await?;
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
                &RestoreOptions { target, include, dry_run, overwrite: !no_overwrite, verify },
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
            if st.attributes_failed > 0 {
                println!(
                    "{} extended attributes or ACLs could not be set (-v shows them; some need root)",
                    st.attributes_failed
                );
            }
            if st.errors > 0 {
                return Ok(3);
            }
        }

        Command::Cat { repo, snapshot, path, job, host } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let snap = r.find_snapshot_of(&snapshot, job.as_deref(), host.as_deref()).await?;
            let tree = r.load_tree(&snap.id).await?;
            let path = path.trim_start_matches('/');
            let node = tree
                .nodes
                .iter()
                .find(|n| n.path == path && n.kind == NodeKind::File)
                .with_context(|| format!("snapshot {} has no file '{path}'", snap.short_id()))?;
            quiet_broken_pipe();
            let mut out = tokio::io::stdout();
            let mut chunks = futures::stream::iter(&node.chunks).map(|id| r.get_chunk(id)).buffered(4);
            while let Some(data) = chunks.next().await {
                out.write_all(&data?).await?;
            }
            out.flush().await?;
        }

        Command::RestoreVm { repo, snapshot, machine, name, job, host, id, storage, keep_mac, folder, server, user, ca_file, insecure, datacenter, datastore, pool, network } => {
            let r = Arc::new(open_repo(&config, &repo.repo, true).await?);
            let snap = r.find_snapshot_of(&snapshot, job.as_deref(), host.as_deref()).await?;
            let tree = r.load_tree(&snap.id).await?;
            let saved: Vec<_> = guest::saved(&tree).into_iter().filter(|s| ["vsphere", "hyperv", "proxmox"].contains(&s.kind.as_str())).collect();
            let Some(machine) = machine else {
                println!("machines in snapshot {} of {}:", snap.short_id(), local(snap.time));
                print_saved(&saved);
                return Ok(0);
            };
            let saved = guest::find(&saved, &machine)?;
            if !saved.complete {
                bail!("the backup of {} is not complete; use an older one", saved.name);
            }
            if saved.kind == "proxmox" {
                let below = format!("{}/", saved.path);
                let archive = tree.nodes.iter().find(|n| n.path.starts_with(&below) && (n.path.ends_with(".vma") || n.path.ends_with(".tar"))).context("the backup has no archive of this machine")?;
                let container = archive.path.ends_with(".tar");
                let file = cron_backup_recovery::disk::open_file(r.clone(), archive).await?;
                let place = cron_backup_recovery::hypervisor::ProxmoxPlace { id, storage, keep_mac };
                let id = tokio::task::spawn_blocking(move || cron_backup_recovery::hypervisor::restore_proxmox(file, container, name.as_deref(), &place)).await??;
                println!("created {} {id} on this Proxmox node. It is switched off.", if container { "container" } else { "virtual machine" });
                return Ok(0);
            }
            if saved.kind == "hyperv" {
                let folder = folder.context("name the folder for the new machine with --folder, e.g. D:\\VMs")?;
                let (saved, title) = (saved.clone(), name.unwrap_or_else(|| saved.name.clone()));
                let shown = title.clone();
                let said = tokio::task::spawn_blocking(move || cron_backup_recovery::hypervisor::restore_hyperv(&r, &tree, &saved, &title, &folder)).await??;
                println!("created virtual machine '{shown}'. It is switched off.");
                if !said.is_empty() {
                    println!("{said}");
                }
                return Ok(0);
            }
            let known = match &server {
                Some(s) => config.jobs.values().flat_map(|j| &j.vsphere).find(|v| v.server == *s),
                None => config.vsphere_of(saved),
            };
            let mut login = match (known, &server) {
                (Some(v), _) => v.login(),
                (None, Some(s)) => Login { server: s.clone(), ..Default::default() },
                (None, None) => bail!("the server this machine came from is not in the config; use --server and --user"),
            };
            if known.is_none() && user.is_none() {
                bail!("--user is needed for {}", login.server);
            }
            if let Some(user) = user {
                login.user = user;
                login.password = "${CBR_VSPHERE_PASSWORD}".into();
                if std::env::var_os("CBR_VSPHERE_PASSWORD").is_none() {
                    if !std::io::stdin().is_terminal() {
                        bail!("set CBR_VSPHERE_PASSWORD to the password of {}", login.user);
                    }
                    std::env::set_var("CBR_VSPHERE_PASSWORD", rpassword::prompt_password(format!("Password of {}: ", login.user))?);
                }
            }
            login.ca_file = ca_file.or(login.ca_file);
            login.insecure |= insecure;

            let name = name.unwrap_or_else(|| saved.name.clone());
            let place = Place { datacenter, datastore, pool, network };
            cron_backup_recovery::vsphere::restore(&r, &tree, saved, &login, &name, &place).await?;
            println!("created virtual machine '{name}' on {}. It is switched off.", login.server);
            println!("If the old machine still runs, do not start this one in the same network: both have the same address.");
        }

        Command::VmFiles { from, machine, path, target } => {
            let (snap, saved, tree, r) = open_snapshot(&config, &from).await?;
            let Some(machine) = machine else {
                println!("machines and disk images in snapshot {} of {}:", snap.short_id(), local(snap.time));
                print_saved(&saved);
                return Ok(0);
            };
            let disks = guest::open_disks(&r, &tree, guest::find(&saved, &machine)?).await?;
            let skipped = tokio::task::spawn_blocking(move || -> Result<usize> {
                let volumes = guest::volumes(&disks)?;
                quiet_broken_pipe();
                match (path, target) {
                    (None, None) => {
                        for v in &volumes {
                            println!("{:<24} {:>10}  {}", v.name, bytes(v.size), v.about);
                        }
                        if volumes.is_empty() {
                            bail!("there is no file system on its disks that cbr knows");
                        }
                        Ok(0)
                    }
                    (Some(p), None) => {
                        for e in guest::list(&volumes, &p)? {
                            let (size, end) = match e.kind {
                                NodeKind::Dir => (String::new(), "/"),
                                NodeKind::Symlink => ("link".into(), ""),
                                NodeKind::File => (bytes(e.size), ""),
                            };
                            let time = e.mtime.and_then(|t| Local.timestamp_opt(t, 0).single()).map(|t| t.format("%Y-%m-%d %H:%M").to_string());
                            println!("{size:>10} {:16} {}{end}", time.unwrap_or_default(), e.name);
                        }
                        Ok(0)
                    }
                    (None, Some(_)) => bail!("name what to copy, e.g. disk0-part2/etc"),
                    (Some(p), Some(t)) => {
                        let done = guest::extract(&volumes, &p, &t)?;
                        println!("{} files ({}) copied to {}", done.files, bytes(done.bytes), t.display());
                        for s in done.skipped.iter().take(20) {
                            println!("  left out: {s}");
                        }
                        if done.skipped.len() > 20 {
                            println!("  and {} more", done.skipped.len() - 20);
                        }
                        Ok(done.skipped.len())
                    }
                }
            })
            .await??;
            return Ok(if skipped > 0 { 3 } else { 0 });
        }

        Command::StartVm { from, machine, memory, cpus, bus, uefi, network, vnc_port, screenshot, after, keep, merge } => {
            let (snap, saved, tree, r) = open_snapshot(&config, &from).await?;
            let found = guest::find(&saved, &machine)?;
            let disks = guest::open_disks(&r, &tree, found).await?;
            // Keeps a prune from deleting the data while the machine uses it.
            let guard = match r.lock(false, "instant recovery").await {
                Ok(g) => Some(g),
                Err(e) => {
                    tracing::warn!("a prune could delete the data of this machine meanwhile: {e:#}");
                    None
                }
            };
            let keep = keep.map(|dir| boot::Changes { dir, of: format!("{} {}", snap.id, found.path) });
            let picture = screenshot.clone();
            let options = BootOptions { memory_mb: memory, cpus, bus, uefi, network, vnc_port, screenshot: screenshot.map(|f| (f, std::time::Duration::from_secs(after))), keep: keep.clone() };
            let name = found.name.clone();
            let work = tokio::task::spawn_blocking(move || match (&options.keep, merge) {
                (Some(changes), true) => boot::merge(disks, changes),
                _ => boot::start(&name, disks, &options).map(|_| Vec::new()),
            });
            let result = work.await?;
            if let Some(g) = guard {
                let _ = r.unlock(g).await;
            }
            for disk in result? {
                println!("{}", disk.display());
            }
            if let (Some(k), false) = (&keep, merge) {
                println!(
                    "the changes are in {}. They need this backup: keep it, or join both with --merge",
                    k.dir.display()
                );
            }
            if let Some(p) = picture {
                println!("look at {} to see whether it started", p.display());
            }
        }

        Command::ServeDisk { from, machine, listen } => {
            let (_, saved, tree, r) = open_snapshot(&config, &from).await?;
            let disks = guest::open_disks(&r, &tree, guest::find(&saved, &machine)?).await?;
            let names: Vec<String> = disks.iter().map(|(n, _)| n.clone()).collect();
            let address = boot::serve_tcp(disks, listen)?;
            for n in names {
                println!("nbd://{address}/{n}");
            }
            println!("press Ctrl-C to stop");
            tokio::signal::ctrl_c().await?;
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
            quiet_broken_pipe();
            for l in &lines {
                println!("{l}");
            }
            println!("{} changes between {} and {}", lines.len(), a.short_id(), b.short_id());
        }

        Command::Computers { what: None } => {
            if let Some(c) = fleet::central(&config)? {
                println!("this computer reports to {} as {}\n", c.address, c.name);
            }
            let all = fleet::list(&config)?;
            if all.is_empty() {
                println!("no other computers yet; make a link for them with `cbr computers add`");
                return Ok(0);
            }
            println!("{:<24} {:<9} {:<20} {:>5}  SYSTEM", "NAME", "STATE", "LAST CONTACT", "JOBS");
            for c in &all {
                let r = c.report.clone().unwrap_or_default();
                println!("{:<24} {:<9} {:<20} {:>5}  {}", c.name, c.state, local(c.seen), r.jobs.len(), r.system);
                c.troubles().iter().for_each(|t| println!("    {t}"));
                r.jobs.iter().filter(|j| j.missed).for_each(|j| println!("    {} missed a scheduled run", j.name));
                if c.outdated {
                    println!("    has cbr {}, older than this computer", r.version);
                }
            }
            return Ok(i32::from(all.iter().any(|c| ["silent", "failed"].contains(&c.state))));
        }

        Command::Computers { what: Some(ComputersCommand::Add { count }) } => {
            let Some((address, print)) = fleet::door(&config)? else {
                bail!("other computers cannot reach this one yet. First run: cbr https --on");
            };
            let code = fleet::new_link(&config, count, &whoami(), false)?;
            audit::note(&config, audit::Entry::new(&whoami(), "command line", "make a link for other computers", &format!("for {count}"), true));
            println!("Run this on the other computer, as root or in a terminal opened as administrator:\n");
            println!("   cbr join \"{}\"\n", fleet::link(&address, &code, print.as_deref()));
            println!("It works for {count} computer(s) within 7 days. Keep it secret until then.");
        }

        Command::Computers { what: Some(ComputersCommand::Remove { name }) } => {
            let name = fleet::remove(&config, &name)?;
            audit::note(&config, audit::Entry::new(&whoami(), "command line", "remove a computer", &name, true));
            println!("{name} is not in the list any more. Its backups go on as before.");
        }

        Command::Join { link, watch_only } => {
            let central = fleet::join(&config, &link, !watch_only).await?;
            audit::note(&config, audit::Entry::new(&whoami(), "command line", "join a central computer", &central.address, true));
            let report = fleet::report(&config, &scheduler::read_history(&config, usize::MAX)?, &Default::default());
            fleet::tell(&central, report).await?;
            println!("{} now shows the backups of this computer, as {}.", central.address, central.name);
            println!("cbr reports every minute while its service runs. To stop: cbr leave");
        }

        Command::Leave => {
            let central = fleet::central(&config)?;
            if !fleet::leave(&config)? {
                println!("this computer does not report to another one");
                return Ok(0);
            }
            let address = central.map(|c| c.address).unwrap_or_default();
            audit::note(&config, audit::Entry::new(&whoami(), "command line", "leave the central computer", &address, true));
            println!("This computer does not report any more. Remove it from the list at {address} too, or it is shown as silent there.");
        }

        Command::User(what) => {
            let (action, target) = match what {
                UserCommand::List => {
                    let all = users::load(&config)?;
                    for (name, r) in users::requests(&config)? {
                        println!("{name} asked for an account on {} from {}: cbr user approve {name} --role ROLE", local(r.asked), r.from);
                    }
                    if all.is_empty() {
                        println!("nobody yet; set a password for the administrator with `cbr user password`");
                        return Ok(0);
                    }
                    println!("{:<24} {:<10} {:<9} LAST SIGN-IN", "NAME", "ROLE", "TWO-STEP");
                    for (name, u) in &all {
                        println!("{name:<24} {:<10} {:<9} {}", u.role.to_string(), if u.has_two_step() { "on" } else { "off" }, u.last_seen.map_or("never".into(), local));
                    }
                    return Ok(0);
                }
                UserCommand::Add { name, role } => {
                    users::add(&config, &name, role, &new_user_password(&name)?)?;
                    println!("{name} can sign in to the dashboard as {role}");
                    ("add a user", format!("{name} as {role}"))
                }
                UserCommand::Invite { role } => {
                    let outside = cron_backup_recovery::https::address(&config);
                    let address = match (&outside, &config.web.listen) {
                        (Some(a), _) => a.clone(),
                        (None, Some(l)) => format!("http://{}/", l.replace("0.0.0.0:", "127.0.0.1:").replace("[::]:", "[::1]:")),
                        (None, None) => bail!("the dashboard is off; run `cbr setup` first"),
                    };
                    let code = users::invite(&config, role, &whoami(), false)?;
                    println!("Send this link to one person. It makes one account with the role {role} and works for {} days:\n", users::INVITE_DAYS);
                    println!("   {address}#invite={code}\n");
                    if outside.is_none() {
                        println!("It opens on this computer only. For others, first run: cbr https --on");
                    }
                    ("invite someone", format!("as {role}"))
                }
                UserCommand::Approve { name, role } => {
                    users::approve(&config, &name, role)?;
                    println!("{name} can sign in to the dashboard as {role}");
                    ("approve an account", format!("{name} as {role}"))
                }
                UserCommand::Decline { name } => {
                    users::decline(&config, &name)?;
                    println!("{name} gets no account");
                    ("decline an account", name)
                }
                UserCommand::Role { name, role } => {
                    users::set_role(&config, &name, role)?;
                    println!("{name} is now {role}");
                    ("change a user", format!("{name}: role {role}"))
                }
                UserCommand::Password { name } => {
                    let all = users::load(&config)?;
                    if all.is_empty() {
                        let name = name.unwrap_or_else(|| users::FIRST.into());
                        users::add(&config, &name, Role::Admin, &new_user_password(&name)?)?;
                        println!("{name} can sign in to the dashboard as administrator. On this computer the password is enough");
                        audit::note(&config, audit::Entry::new(&whoami(), "command line", "add a user", &format!("{name} as admin"), true));
                        return Ok(0);
                    }
                    let name = match name.or_else(|| users::only(&all).map(Into::into)) {
                        Some(n) => n,
                        None => bail!("say whose: {}", all.keys().map(String::as_str).collect::<Vec<_>>().join(", ")),
                    };
                    users::set_password(&config, &name, &new_user_password(&name)?)?;
                    println!("the password of {name} is changed");
                    ("change a user", format!("{name}: new password"))
                }
                UserCommand::ResetTwoStep { name } => {
                    users::disable_two_step(&config, &name)?;
                    println!("{name} signs in with the password only, until two-step sign-in is set up again");
                    ("change a user", format!("{name}: two-step sign-in off"))
                }
                UserCommand::Remove { name } => {
                    users::remove(&config, &name)?;
                    println!("{name} is deleted");
                    ("delete a user", name)
                }
            };
            audit::note(&config, audit::Entry::new(&whoami(), "command line", action, &target, true));
        }

        Command::Audit { number, verify, json } => {
            if verify {
                let (count, last) = audit::verify(&config)?;
                println!("{count} lines, none changed or missing between them. Checksum of the last line: {last}");
                println!("Lines cut off at the end only show if you compare the number and checksum with an earlier copy.");
                return Ok(0);
            }
            let entries = audit::read(&config, number)?;
            quiet_broken_pipe();
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
                return Ok(0);
            }
            for e in &entries {
                println!("{:<20} {:<18} {:<16} {}{}{}", local(e.time), e.who, e.from, e.action, if e.target.is_empty() { String::new() } else { format!(": {}", e.target) }, if e.ok { "" } else { "  REFUSED OR FAILED" });
            }
        }

        Command::Trust { snapshot, repo } => {
            let cleared = cron_backup_recovery::alarm::trust(&config, &snapshot, repo.as_deref()).await?;
            match cleared.is_empty() {
                true => println!("this backup has no alarm"),
                false => println!("alarm cleared in {}. Retention may delete old backups again", cleared.join(", ")),
            }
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
                let mut ids = Vec::new();
                for spec in &snapshots {
                    ids.push(match spec.as_str() {
                        "latest" => r.find_snapshot(spec, job.as_deref()).await?.id,
                        // By id only, so that damaged snapshots can be removed too.
                        _ => r.resolve_snapshot_id(spec).await?,
                    });
                }
                if !dry_run {
                    maintenance::forget_ids(&r, &ids).await?;
                }
                for id in &ids {
                    println!("{} {}", if dry_run { "would remove" } else { "removed" }, &id[..8.min(id.len())]);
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

        Command::Check { repo, read_data, sample, repair } => {
            let r = open_repo(&config, &repo.repo, true).await?;
            let rep = maintenance::check_with(&r, sample.unwrap_or(if read_data { 100 } else { 0 }), repair).await?;
            print_check(&rep);
            if rep.ok() {
                println!("no errors found");
            } else {
                println!(
                    "repository has errors: {} missing, {} damaged, {} unreadable chunks, {} broken snapshots",
                    rep.missing.len(),
                    rep.damaged.len(),
                    rep.unreadable.len(),
                    rep.broken_snapshots.len()
                );
                if rep.removed_chunks > 0 {
                    println!(
                        "removed {} damaged chunks; run your backup jobs now to upload them again",
                        rep.removed_chunks
                    );
                } else if !rep.damaged.is_empty() {
                    println!("`cbr check --repair` lets the next backup replace damaged chunks");
                }
                return Ok(1);
            }
        }

        Command::Copy { from, to, job } => {
            let src = open_repo(&config, &from, true).await?;
            let dst = open_repo(&config, &to, true).await?;
            let copied = copy::copy(&src, &dst, job.as_deref()).await?;
            println!("copied {} snapshot(s) from '{from}' to '{to}'", copied.snapshots.len());
            if let Some(problem) = copied.problem(&from) {
                println!("{problem}");
                return Ok(1);
            }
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

        Command::Validate => {
            let path = cli.config.clone().unwrap_or_else(Config::default_path);
            if !path.exists() {
                bail!("no config file at {}", path.display());
            }
            println!("config file {}", path.display());
            return Ok(validate_config(&config));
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
                    job.sources
                        .iter()
                        .map(|p| p.display().to_string())
                        .chain(job.extras().iter().map(|e| e.label()))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }

        Command::Https { on, off } => {
            let config = if on.is_some() || off {
                if on.is_some() && config.web.token.is_none() && users::load(&config)?.is_empty() {
                    bail!("nobody can sign in yet. First: cbr user password");
                }
                let file = config.file.clone().context("cbr runs without a config file; run `cbr setup` first")?;
                let new = cron_backup_recovery::setup::set_https(&file, on.as_deref())?;
                audit::note(&config, audit::Entry::new(&whoami(), "command line", if off { "switch HTTPS off" } else { "switch HTTPS on" }, on.as_deref().unwrap_or(""), true));
                println!("Saved. Restart cbr to use it: `systemctl restart cbr` on Linux, `launchctl kickstart -k system/io.github.kemboi14.cbr` on a Mac, or restart its task on Windows.\n");
                new
            } else {
                config
            };
            let Some(listen) = &config.web.https_listen else {
                println!("Other computers cannot open this dashboard. To allow it: cbr https --on");
                return Ok(0);
            };
            let identity = cron_backup_recovery::https::identity(&config)?;
            let port = listen.rsplit(':').next().unwrap_or_default();
            println!("In the app on the other computer, open:  https://{}:{port}", cron_backup_recovery::repo::hostname());
            println!("(or the IP address of this computer; its firewall must allow port {port})\n");
            println!("It must show this fingerprint:\n\n  {}\n  {}", &identity.fingerprint[..39], &identity.fingerprint[40..]);
        }

        Command::AppLink => {
            let listen = config.web.listen.as_deref().context("the dashboard is off")?;
            let token = config.web.token.as_deref().map(cron_backup_recovery::config::expand_env).transpose()?;
            // A server that listens everywhere is reached here on the local address.
            let address = listen.replace("0.0.0.0:", "127.0.0.1:").replace("[::]:", "[::1]:");
            println!("http://{address}/{}", token.map(|t| format!("#token={}", t.trim())).unwrap_or_default());
        }

        Command::Setup { admin } => {
            let path = cli.config.clone().unwrap_or_else(Config::default_path);
            let (listen, token) = cron_backup_recovery::setup::prepare(&path)?;
            if let Some(name) = admin {
                let config = Config::load(&path)?;
                users::add(&config, &name, Role::Admin, &new_user_password(&name)?)?;
                audit::note(&config, audit::Entry::new("setup", "command line", "add a user", &format!("{name} as admin"), true));
                println!("{name} can sign in to the dashboard at http://{listen} as administrator");
                return Ok(0);
            }
            println!("The dashboard can now manage cbr. Settings: {}\n", path.display());
            println!("1. Start cbr, or restart it if it runs already: `cbr daemon`, or restart its service.");
            println!("2. Open this link. It signs you in, so do not share it:\n");
            println!("   http://{listen}/#token={token}\n");
            println!("Whoever has this token can read and write files as the user that runs cbr.");
        }

        Command::Dotfiles { repo, home, schedule } => {
            use cron_backup_recovery::dotfiles;
            let file = config.file.clone().filter(|f| f.exists()).context("there is no config file yet; run `cbr setup` first and add storage")?;
            let repo = only_repository(&config, repo)?;
            let (home, user) = dotfiles::home(home).context("cannot find your home folder; use --home")?;
            let home = std::path::absolute(&home)?;
            if !home.is_dir() {
                bail!("{} is not a folder", home.display());
            }
            let new = cron_backup_recovery::setup::set_dotfiles(&file, &home, user.as_deref(), &repo, &schedule)?;
            audit::note(&config, audit::Entry::new(&whoami(), "command line", "back up dot files", &home.display().to_string(), true));
            println!("The job '{}' now backs up the dot files in {} and the list of installed programs to '{repo}'.\n", dotfiles::JOB, home.display());
            if new.repository(&repo)?.resolve_password().ok().flatten().is_none() {
                println!("Careful: no password is set for '{repo}'. If it is not encrypted, whoever can read it can read your keys, such as those in .ssh.\n");
            }
            println!("Try it now:             cbr run {}", dotfiles::JOB);
            println!("By itself, {schedule}:   while the cbr service runs. Restart it once to use the new job");
            println!("On a new computer:      cbr restore -r {repo} latest --job {} --target FOLDER", dotfiles::JOB);
        }

        Command::Server { repo, schedule } => {
            use cron_backup_recovery::server;
            if !cfg!(target_os = "linux") {
                bail!("`cbr server` is for Linux. On other systems, add a job in the dashboard");
            }
            let file = config.file.clone().filter(|f| f.exists()).context("there is no config file yet; run `cbr setup` first and add storage")?;
            let repo = only_repository(&config, repo)?;
            let new = cron_backup_recovery::setup::set_server(&file, &server::stores(&config, &repo)?, &repo, schedule.as_deref())?;
            let schedule = new.job(server::JOB)?.schedule.clone().unwrap_or_default();
            audit::note(&config, audit::Entry::new(&whoami(), "command line", "back up this server", &repo, true));
            println!("The job '{}' now backs up this server to '{repo}': its own disks, but no network shares and containers.\n", server::JOB);
            if new.repository(&repo)?.resolve_password().ok().flatten().is_none() {
                println!("Careful: no password is set for '{repo}'. If it is not encrypted, whoever can read it has the keys and password hashes of this server.\n");
            }
            for name in server::databases(std::path::Path::new("/")) {
                println!("{name} seems to be here. Its files change while they are copied, so back it up with its own tools too:\n  see Databases in the README, or Setup in the dashboard.\n");
            }
            println!("Try it now:           cbr run {}", server::JOB);
            println!("By itself, {schedule}:   while the cbr service runs. Restart it once to use the new job");
            println!("After a disaster:     see 'A Linux server is lost' in EMERGENCY.md. Keep a recovery kit elsewhere: cbr recovery-kit");
        }

        Command::Undelete { repo, before, dry_run } => {
            let before = before.map(|t| parse_time(&t)).transpose()?;
            let op = storage::build_operator(&config.repository(&repo.repo)?)?;
            let r = cron_backup_recovery::undelete::undelete(&op, before, dry_run).await?;
            let what = if dry_run { "would be put back" } else { "put back" };
            println!("{} files looked at, {} {what}", r.looked_at, r.restored.len());
            if !dry_run {
                println!("now run `cbr check -r {} --read-data` to verify all of it", repo.repo);
            }
        }

        Command::Report { send } => {
            if send {
                cron_backup_recovery::notify::send_report(&config).await?;
                println!("report sent");
            } else {
                let runs = scheduler::read_history(&config, usize::MAX)?;
                let (subject, text) = cron_backup_recovery::notify::report(&config, &runs, 7);
                quiet_broken_pipe();
                println!("{subject}\n\n{text}");
            }
        }

        Command::Daemon { web } => {
            let web = web.or_else(|| config.web.listen.clone());
            scheduler::daemon(Arc::new(config), web).await?;
        }

        Command::History { limit, job, json } => {
            let mut runs = scheduler::read_history(&config, usize::MAX)?;
            runs.retain(|r| job.as_ref().is_none_or(|j| r.job == *j));
            let runs = runs.split_off(runs.len().saturating_sub(limit));
            quiet_broken_pipe();
            if json {
                println!("{}", serde_json::to_string_pretty(&runs)?);
                return Ok(0);
            }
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
            let r = Repo::open_locks_only(&repo.repo, op).await?;
            let n = r.remove_locks(all).await?;
            println!("removed {n} lock(s)");
        }

        Command::Completions { .. } => unreachable!("handled before loading the config"),

        Command::Backends => {
            for (name, desc) in storage::BACKENDS {
                println!("{name:<12} {desc}");
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_options_do_not_clash() {
        <super::Cli as clap::CommandFactory>::command().debug_assert();
    }
}

# Cron Backup and Recovery (`cbr`)

Scheduled, deduplicated, compressed and encrypted backups for Linux, Windows and macOS, written in
Rust. It backs up files and running databases: SAP HANA, PostgreSQL, MySQL, MariaDB, SQL
Server, MongoDB, Redis, SQLite, and anything else that has a dump command.
`cbr` keeps forever-incremental restore points of files and folders on local disks,
NAS, Amazon S3 and any S3-compatible service, Azure, Google Cloud, Backblaze B2,
SFTP, WebDAV, FTP and more. A built-in cron scheduler runs jobs on their own.

![The dashboard: every backup job with its recent runs and next run (example data)](docs/jobs.png)

## Features

| Feature | Description |
|---|---|
| **Web dashboard** | `cbr daemon` serves a browser console: overall health, live progress, run history, a file browser for every snapshot and a "Run now" button. After `cbr setup` it also adds storage, jobs and alerts, restores into a new folder and downloads single files. Light and dark, desktop and phone. |
| **People and roles** | Viewers, operators, restorers and administrators, each with their own password and, if wanted, two-step sign-in. An audit log shows who did what. |
| **Many computers, one page** | Any number of computers report to a central one: see all their backups on one page, start them from there, and be told when one fails or a computer goes silent. |
| **Forever-incremental** | After the first full backup, only changed data is read and uploaded. Files with an unchanged size, mtime and ctime are not even re-read. |
| **Global deduplication** | Content-defined chunking (FastCDC, ~1 MiB chunks) dedups across files, snapshots, jobs and machines that share a repository. Chunking, hashing and encryption run on all CPU cores (up to 8). |
| **Compression** | LZ4, used only when it actually shrinks a chunk. |
| **Encryption** | XChaCha20-Poly1305 authenticated encryption. Keys are sealed with an Argon2id password hash. Chunk ids are keyed BLAKE3 hashes, so they reveal nothing about content. |
| **Many storage backends** | Powered by Apache OpenDAL: see `cbr backends`. |
| **Cron scheduling** | `cbr daemon` runs every job on its cron expression and lets running jobs finish when stopped. |
| **Retention (GFS)** | keep-last / hourly / daily / weekly / monthly / yearly per job, with optional automatic prune. |
| **Backup copy (3-2-1)** | Replicate a job's snapshots to an offsite repository. The copy can use a different backend and password, and only missing data is sent. |
| **Restore** | Restore a whole snapshot, or matching paths only, to the original location or anywhere else. Restores are atomic per file, keep permissions, ownership (when run as root), ACLs, extended attributes, mtimes, symlinks and names in any encoding, and skip files that are already up to date. |
| **Emergencies** | Scheduled restore drills that really restore and check the newest backup, a recovery kit for a new computer, and `cbr ready`, which says what is still missing. See the [emergency plan](docs/EMERGENCY.md). |
| **Verification** | `cbr check` finds missing data. `--read-data` downloads and verifies every chunk, so corruption or tampering is reported. `--repair` lets the next backup replace damaged chunks. The daemon can do this on a schedule and show the result in the dashboard. |
| **Databases and disks** | SAP HANA, PostgreSQL, MySQL, MariaDB, SQL Server, MongoDB, Redis, SQLite, and whole disks. |
| **Virtual machines** | All or some machines of VMware vSphere/ESXi, Hyper-V, Proxmox VE and KVM, while they run and with nothing installed in them. `cbr restore-vm` creates a machine again. Open a machine's backup and take out single files, or start it straight from the backup. Restore drills can start machines as a test, and VMware machines can have a standby copy on a second server. |
| **Job pipeline** | Pre/post hooks, job history, e-mail reports, alerts to Slack, Teams, Discord, Google Chat or any webhook, Prometheus metrics, exit codes for monitoring. |

## Install

Download from the releases on GitHub. Each has the backup service, which works in the background,
and a desktop app with its own window to manage it. The app only shows and controls: backups also
run while it is closed.

| System | Files | Then |
|---|---|---|
| Windows 10, 11, Server | `cbr-…-windows-x64-setup.exe` | Open it and set a password for the app. |
| macOS 11 or newer | `cbr-…-macos.pkg` | Open it, see [On a Mac](#on-a-mac). |
| Debian, Ubuntu | `cbr_…_amd64.deb`, `cbr-desktop_…_amd64.deb` | `sudo apt install ./cbr_*.deb ./cbr-desktop_*.deb` |
| Fedora | `cbr-….rpm`, `cbr-desktop-….rpm` | `sudo dnf install ./cbr-*.rpm` |
| RHEL, AlmaLinux, Rocky | `cbr-0….rpm`, without the app | `sudo dnf install ./cbr-0*.rpm`, on version 7 `sudo yum install` |
| SUSE Linux Enterprise | `cbr-0….rpm`, without the app | `sudo zypper install --allow-unsigned-rpm ./cbr-0*.rpm` |
| openSUSE | `cbr-….rpm`, `cbr-desktop-….rpm` | `sudo zypper install --allow-unsigned-rpm ./cbr-*.rpm` |
| Arch | `cbr-….pkg.tar.zst`, `cbr-desktop-….pkg.tar.zst` | `sudo pacman -U ./cbr-*.pkg.tar.zst` |

Then open *Backup and Recovery*, set a password if you have not yet, and continue. On this computer
the password is all it asks for. A server without a screen needs only the `cbr` package:
`sudo cbr user password`.
The app can also open other computers, under *Computers* at the top; see
[Other computers](#other-computers).

* The Windows program is not signed, so Windows may warn: *More info → Run anyway*. Compare
  `SHA256SUMS` first.
* The app shows its pages with the web component of the system (WebView2 on Windows, WebKit on
  macOS, WebKitGTK on Linux), not in your browser. Ubuntu 22.04, Debian 12 or newer have it; RHEL does not.
* `cbr` itself needs glibc 2.17 or newer: RHEL 7, SUSE Linux Enterprise 12, Debian 8, Ubuntu 14.04 and
  everything after. The service needs systemd. Where there is no app, open http://127.0.0.1:8484 in a browser.
* Without an installer: `cbr-…-windows-x64.zip` with `install-windows.ps1`, or
  `cbr-…-linux-x64.tar.gz` with `install-linux.sh`.
* From source: see [Development](#development).

### On a Mac

One package for Macs with Apple and with Intel processors. It is not signed, so macOS first refuses to
open it. Compare `SHA256SUMS`, try to open it once, then choose *System Settings → Privacy & Security →
Open Anyway*. Or in a terminal: `sudo installer -pkg cbr-*-macos.pkg -target /`.

* **Let cbr read your files.** macOS keeps programs out of Documents, Desktop, Mail and other folders
  until you allow it: *System Settings → Privacy & Security → Full Disk Access → +*, press
  ⌘⇧G, enter `/Library/cbr/cbr` and switch it on. Then restart the Mac. The *Emergency* page
  says if this is still to do, also after an update.
* Files that are only in iCloud are not on the Mac, so they may be missing from the backup.
* The service finds only the programs that come with macOS. For database tools from Homebrew, set the
  whole path in the config file, such as `program = "/opt/homebrew/bin/pg_dump"`.
* Settings are in `/etc/cbr/cbr.toml`, messages of the service in `/var/log/cbr.log`.
* To remove it: `sudo /Library/cbr/uninstall.sh`. Settings and backups stay.
* Each version is tried on macOS 15 and 26. Older ones should work, but are not tried. Neither are whole
  disks and starting virtual machines on a Mac.

## Quick start

```sh
cbr setup        # makes a config file and an access token, and prints a link
cbr daemon       # or start the service
```

Open the link. The *Setup* page asks where the backups go (a disk, a server or one of more than
20 cloud services, with the steps for each), tests the connection, and then asks what to back up
and when. It takes effect at once.

![Adding storage in the dashboard](docs/setup.png)

* Secrets go into private files in the folder `secrets` next to the config file, which refers to
  them as `${file:PATH}`. Comments and options you added by hand are kept, and the version before
  the last change is in `cbr.toml.bak`.
* **Whoever has the token can read and write files as the user that runs `cbr`.** To reach the
  dashboard from another computer, use `cbr https --on`, an SSH tunnel or an HTTPS proxy. `manage = false` in `[web]`
  switches managing off again.
* Commands around a job, disk images and KVM machines are only set in the config file.

## Quick start (no config file)

A repository name containing `/` is treated as a local directory:

```sh
cbr init -r /mnt/usb/backups               # asks for a password
cbr backup -r /mnt/usb/backups ~/Documents ~/Pictures
cbr snapshots -r /mnt/usb/backups
cbr restore -r /mnt/usb/backups latest --target /tmp/restore
```

## Configured jobs

Copy [`examples/cbr.toml`](examples/cbr.toml) to `~/.config/cbr/cbr.toml` (or
`/etc/cbr/cbr.toml`) and edit it. A minimal setup:

```toml
[repositories.offsite]
backend = "s3"                      # or minio/wasabi/r2 aliases, azblob, gcs, b2, sftp, ...
password_env = "CBR_OFFSITE_PASSWORD"
[repositories.offsite.options]
bucket = "my-backups"
region = "eu-west-1"
root = "/cbr"
access_key_id = "${AWS_ACCESS_KEY_ID}"
secret_access_key = "${AWS_SECRET_ACCESS_KEY}"

[jobs.home]
repository = "offsite"
sources = ["/home"]
schedule = "0 2 * * *"              # daily at 02:00
exclude = ["**/.cache", "**/node_modules", "*.tmp"]
prune = true
[jobs.home.retention]
keep_daily = 7
keep_weekly = 4
keep_monthly = 12
```

```sh
cbr validate              # check the config, variables and sources
cbr init -r offsite
cbr jobs                  # jobs and their next run
cbr run home              # run a job now (exit code 0 ok, 3 warning, 1 failed)
cbr daemon                # run all jobs on schedule
cbr history               # past runs
```

For S3-compatible services (MinIO, Wasabi, Cloudflare R2, Ceph, DigitalOcean Spaces,
Hetzner, Scaleway, ...), set `endpoint` in the options. Option names match
[OpenDAL's service options](https://opendal.apache.org/docs/rust/opendal/services/).
Values can use `${ENV_VAR}` so secrets stay out of the file.

### Dot files

```sh
cbr dotfiles                  # with sudo, if cbr runs as a service: still your files, not those of root
cbr run dotfiles              # the first time; later once a day by itself
```

This adds a job for everything in your home folder that starts with a dot, such as `.bashrc`, `.config`,
`.gitconfig` and `.ssh`, also what comes later. Caches and downloads that programs get again by themselves
are left out. The job is written into the config file, where you can change it.

The backup also has `databases/command/programs.txt`: what you installed with apt, dnf, pacman, apk, snap,
Flatpak and Homebrew, the extensions of VS Code, and on Windows the names of all programs. On a new
computer, get everything into a folder and take from there what you want:

```sh
cbr restore -r REPO latest --job dotfiles --target ~/old
```

`.ssh` and similar folders hold keys, so use a repository with a password. Settings of Mac and Windows
programs that are not in dot files, in `~/Library` and `AppData`, are not included.

### A whole Linux server

For servers with Red Hat Enterprise Linux, SUSE, and others:

```sh
sudo cbr server               # -r REPO if there are several, --schedule "0 2 * * *"
sudo cbr run server           # the first time; later every night by itself
```

This adds a job called `server` with:

* **All files on the server's own disks,** also where `/var`, `/home` or `/opt` are LVM volumes or Btrfs
  subvolumes of their own. Left out are network shares, images and running containers, what the kernel
  makes (`/proc`, `/sys`), Snapper snapshots, caches, temporary files, and repositories on this server.
  Volumes of Docker and Podman are included, and how each container was started.
  Disks that systemd mounts on demand are mounted for the backup. If one cannot be, the run has a warning.
* **How it is built,** in `databases/command/system.txt`: partitions, LVM, RAID, multipath, Btrfs, boot,
  network, firewall, enabled services, SELinux, subscription, package sources and every package with its
  version. `programs.txt` has the ones that you installed yourself.
* Owners, permissions, ACLs, capabilities, SELinux labels and hard links.
* A monthly test that really restores `/etc`.

It does not stop programs or freeze the disks. A database that is running needs its own backup too, see
[Databases](#databases); `cbr server` names the ones it finds, and leaves out the data files of SAP HANA.
Running `cbr server` again brings the job up to date and keeps your schedule, sources and exclusions.
To rebuild a lost server, see the [emergency plan](docs/EMERGENCY.md#a-linux-server-is-lost).

In a job of your own, use `local_only = true` for the same choice of disks. `one_file_system = true` stays
on one volume: with the source `/` it misses `/var` and `/home` where these are volumes or subvolumes.

### Passwords

For each encrypted repository, cbr looks for the password in this order:
`password`, `password_env` (variable name), `password_file`, then the
`CBR_PASSWORD` variable. If none is set, it asks on the terminal. The daemon cannot
ask, so give it one of the first four. **Without the password, backups cannot be
restored.** Use `cbr init --no-encryption` for an unencrypted repository.

### Schedules

* 5 fields, standard cron: `min hour day month weekday`; `0` or `7` is Sunday.
  Examples: `0 2 * * *`, `30 1 * * MON-FRI`, `0 */6 * * *`
* 6 or 7 fields with seconds: `sec min hour day month weekday [year]`
  (in this form `1` is Sunday, so prefer weekday names)
* `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`
* If both a day of month and a weekday are set, both must match. (Classic cron runs
  when either matches.)

A run that was due while the daemon was off is skipped, and the dashboard says so. Set
`catch_up = true` on a job to run it as soon as the daemon starts instead.

With `retries = 2` a scheduled run that fails is tried again up to twice, 10 minutes apart. Nobody is
told until the last try has failed too. `cbr` does not try again if the next scheduled run comes first,
or after a run started by hand. `pre_command` and `post_command` run each time.

### Job options

| Option | |
|---|---|
| `pre_command`, `post_command` | Shell commands around the job. A failing `pre_command` aborts it. |
| `hook_timeout_secs` | Stop a command that runs longer than this (default: no limit) |
| `catch_up` | Make up for a missed run when the daemon starts |
| `retries`, `retry_wait_minutes` | Try a failed scheduled run again so often (default: 0), after so many minutes (default: 10) |
| `max_age_hours` | Tell when the newest backup is older than this, whatever the reason, even if nothing ran at all (default: never) |
| `drill_schedule` | When the daemon tests a restore of the newest backup (cron expression, e.g. `"@monthly"`) |
| `drill_repository` | Test the restore from this copy instead of `repository` |
| `drill_include` | Restore only these paths in a drill, for jobs too big for a full one |
| `drill_command` | Your own test of the restored files in `$CBR_DRILL_DIR`, e.g. loading a dump into a scratch database |
| `[[jobs.NAME.boot_test]]` | Start machines from the backup in each drill, see [Boot tests](#boot-tests) |
| `[[jobs.NAME.replicate]]` | Switched-off copies of VMware machines, see [Standby copies](#standby-copies) |
| `ransomware_check` | `false` turns the [ransomware alarm](#protection-against-ransomware) off for this job |
| `webhook_url`, `webhook_on` | Where to report results, and when: `"always"` (default) or `"problems"`. Also in `[general]`. |

### Repository options

| Option | |
|---|---|
| `check_schedule` | When the daemon verifies the repository (cron expression) |
| `check_data_percent` | Share of the data to download and verify each time, picked at random (default 5). 0 only checks that everything is present. Cloud providers may charge for downloads. |
| `upload_limit_kib` | Average upload rate limit in KiB/s |
| `immutable` | Set to `true` if the storage has object lock, so that `cbr ready` knows |

A backup you have never restored is a hope, not a backup: set `check_schedule` on every
repository and `drill_schedule` on every job.

In `[general]`, `lock_wait_secs` (default 600) is how long an operation waits for another
one, such as a prune, to release the repository.

If a snapshot has no files although earlier ones did, the source is probably not mounted.
The job then ends with a warning and removes no old snapshots.

### Ready for an emergency

```sh
cbr ready                 # could I recover today? (exit code 0 yes, 3 could be better, 1 no)
cbr drill --all           # restore every job's newest backup to a scratch folder and check it
cbr recovery-kit          # settings, keys, program and instructions for a new computer
```

![The Emergency page: what would go wrong today, and how to fix it (example data)](docs/emergency.png)

* A **drill** restores into a private folder, reads every file back, and tests database dumps:
  with `pg_restore` and `sqlite3` if installed, otherwise by their start and end marks. Then it
  deletes the files. It needs free space for the whole job plus 1 GiB, or it stops before it starts.
  `drill_dir` in `[general]` picks another disk (default: in `state_dir`).
* The **recovery kit** contains no passwords unless you add `--with-passwords` or they are written
  in `cbr.toml`. Keep it away from the computer.
* The [emergency plan](docs/EMERGENCY.md) says what to prepare, and what to do after a fire,
  ransomware or a mistake.

### Alerts and reports

```toml
[email]
server = "smtp.example.com"       # port 587 with STARTTLS; security = "tls" uses port 465
username = "backup@example.com"
password = "${file:/etc/cbr/secrets/email.password}"
from = "backup@example.com"
to = ["admin@example.com"]
on = "problems"                   # or "always"
report_schedule = "0 8 * * MON"   # summary of the last 7 days
```

`webhook_url` in `[general]` or a job posts to a chat or your own service. Incoming webhooks of
Slack, Microsoft Teams, Discord and Google Chat get readable text, all others the result as JSON.
`cbr report` prints the summary, `cbr report --send` mails it. On a central computer it also covers
[all others](#all-computers-on-one-page).

Set `max_age_hours` on jobs that matter, e.g. `30` for a daily one: you are told once when the newest
backup gets older than that, and once when there is a new one. The daemon must be running for this; for
a computer that is off, a central computer tells you.

### Protection against ransomware

**The alarm.** Every backup is compared with the one before. It raises an alarm if

* many files were replaced by data that looks encrypted, and could be read before,
* half of the files, and at least 50, are gone from the disk,
* the same new ransom note is in several folders, or
* at least 80 % of a virtual disk changed at once, although it normally changes little.

The job then ends with a warning, the dashboard marks the backup as *Suspicious*, and **retention
deletes no backup of that job from before the alarm**, however many normal-looking backups follow.
Standby copies are not updated either. If the files are fine, press *The files are fine* on the
Restore page or run `cbr trust SNAPSHOT`. Until then the backups need more space.

This is a warning, not a virus scanner. It misses an attack that changes few files at a time, and
encryption inside a virtual machine unless nearly the whole disk changes.

**Backups that cannot be deleted.** Someone who controls this computer can use its keys to delete the backups. A bucket with object
lock refuses that. At the provider, create the bucket with object lock and a default retention,
for example 30 days. Then tick *Object lock* on the Setup page, or set:

```toml
[repositories.offsite]
immutable = true
[repositories.offsite.options]
checksum_algorithm = "crc32c"     # needed for uploads to such a bucket
enable_versioning = "true"        # lets `cbr undelete` see old versions
```

After an attack, bring everything back with new keys, then check it:

```sh
cbr undelete -r offsite --dry-run                          # deleted files
cbr undelete -r offsite --before "2026-12-24 18:00"        # also undo later changes
cbr check -r offsite --read-data
```

Data stays until its lock ends, also after `prune`, so it needs more space. Add a lifecycle rule
that removes old versions after that time. Tested with SeaweedFS as the S3 server.

### Running as a service

```sh
sudo install -m 644 deploy/cbr.service /etc/systemd/system/
sudo systemctl enable --now cbr
journalctl -u cbr -f
```

The unit limits what the daemon can change in the system, but not which files it can read,
and it leaves `sudo` in hooks working.

Put passwords and credentials in `/etc/cbr/cbr.env` (mode 600), for example
`CBR_OFFSITE_PASSWORD=...`.

If you prefer plain cron, skip the daemon and call `cbr run <job>` from crontab.

### Databases

Copying the files of a running database gives a broken backup. `cbr` runs the database's own
backup tool instead, so that tool must be installed where `cbr` runs:

```toml
[jobs.databases]
repository = "nas"
schedule = "0 1 * * *"

[[jobs.databases.databases]]
type = "postgresql"
host = "db1"
user = "backup"
password = "${PG_PASSWORD}"     # given to the tool privately, not on its command line
database = "shop"               # leave out to back up all databases
```

| `type` | Tool | Needs | In the snapshot | Tested against |
|---|---|---|---|---|
| `postgresql` | `pg_dump`, `pg_dumpall` | | `databases/postgresql/NAME.dump`, or `all.sql` with roles | real server |
| `mysql` | `mysqldump` | | `databases/mysql/NAME.sql` | real server |
| `mariadb` | `mariadb-dump` | | `databases/mariadb/NAME.sql` | real server |
| `mongodb` | `mongodump` | | `databases/mongodb/NAME.archive` | real server |
| `redis` | `redis-cli` | | `databases/redis/NAME.rdb` | real server |
| `sqlite` | `sqlite3` | `path` | `databases/sqlite/NAME.db` | real database |
| `mssql` | `sqlcmd` | `database`, `staging_dir` | `databases/mssql/NAME/….bak` | **not yet on a real server** |
| `hana` | `hdbsql` | `user_key`, `staging_dir` | `databases/hana/NAME/…_databackup_…` | **not yet on a real server** |
| `command` | any | `name`, `command` | `databases/command/NAME` | |

* If a dump fails, the job fails and no snapshot is made. Older ones stay as they were.
* More options: `port`, `name`, `args` (extra arguments), `program` (full path of the tool)
  and `run_as` (system user, when `cbr` runs as root; e.g. `run_as = "postgres"`).
* MySQL and MariaDB dumps are consistent for InnoDB tables. MongoDB dumps of a busy replica
  set need `args = ["--oplog"]`.
* `type = "command"` stores what a command prints, for example
  `docker exec app tar c /data`, `slapcat` or `virsh dumpxml vm1`. In a pipeline only the last
  command's failure is seen, unless the shell supports `set -o pipefail`.

`cbr cat` writes a dump straight into a database, without a file in between:

```sh
cbr cat -r nas latest databases/postgresql/shop.dump --job databases | pg_restore -d shop_restored
cbr cat -r nas latest databases/mariadb/shop.sql --job databases | mariadb
cbr cat -r nas latest databases/mongodb/all.archive --job databases | mongorestore --archive
```

On Windows use `cmd` for such pipes; Windows PowerShell changes binary data. For Redis and
SQLite, stop the program and put the restored file in place of the old one.

#### SAP HANA

```toml
[jobs.hana]
repository = "nas"
schedule = "0 1 * * *"
sources = ["/hana/backup/log"]          # HANA's log backups, for recovery to a point in time

[[jobs.hana.databases]]                 # the system database
type = "hana"
name = "SYSTEMDB"
user_key = "CBRBACKUP"
staging_dir = "/hana/backup/cbr"
run_as = "hdbadm"
program = "/usr/sap/HDB/HDB00/exe/hdbsql"

[[jobs.hana.databases]]                 # one entry per tenant
type = "hana"
database = "HDB"
user_key = "CBRBACKUP"
staging_dir = "/hana/backup/cbr"
run_as = "hdbadm"
program = "/usr/sap/HDB/HDB00/exe/hdbsql"
```

1. Create a database user in SYSTEMDB with the privileges for backups (`BACKUP ADMIN`,
   `CATALOG READ`, and `DATABASE BACKUP ADMIN` for tenants).
2. As `hdbadm`, store its login: `hdbuserstore -i SET CBRBACKUP HOST:30013 USER` (instance 00).
3. Create the staging folder, owned by `hdbadm`, with room for one full data backup.

HANA writes a complete data backup (`BACKUP DATA … USING FILE`) to the staging folder. `cbr`
stores it and then deletes its own files there. To recover, restore the files from the
snapshot and use SAP HANA cockpit or `RECOVER DATA … USING FILE` with their common prefix.
Schedule the job more often if you need newer log backups off the server.

This uses backups to files. **Try a backup and a recovery on a test system first**: this has
been tested only with a stand-in for `hdbsql`.

**Backint (experimental).** HANA can also hand its data and log backups straight to `cbr`,
without a staging folder:

1. Make a config file that `hdbadm` can read, with the repository and
   `[backint]` / `repository = "nas"`. Give it the password with `password_file`.
2. Link the program: `ln -s /usr/local/bin/cbr /usr/sap/HDB/SYS/global/hdb/opt/hdbbackint`
3. Set `data_backup_parameter_file` and `log_backup_parameter_file` in the `[backup]` section
   of `global.ini` to that config file, and `log_backup_using_backint = true`.

SAP certifies Backint programs; `cbr` is **not certified** and has never run with a real HANA.
SAP does not publish the interface, so it was written after Google's open source agent and
tested with simulated calls. Do not use it for a system you depend on. Retention policies skip
these snapshots: delete old backups in HANA, then run `cbr prune` to free the space. A `prune`
or `check --repair` makes HANA's log backups wait until it ends.

### VMware, Hyper-V and Proxmox

In the dashboard: *Setup → Add job → Add virtual machines*. Or in the config file:

```toml
[jobs.vms]
repository = "nas"
schedule = "0 1 * * *"

[[jobs.vms.vsphere]]                    # a vCenter, or a single ESXi host; from any computer
server = "vcenter.example.com"
user = "backup@vsphere.local"
password = "${file:/etc/cbr/vcenter.password}"
ca_file = "/etc/cbr/vcenter-ca.pem"     # or insecure = true in a network you trust
machines = ["web*", "db01"]             # default: all, also ones added later
exclude = ["*-test"]
quiesce = true                          # default; clean file systems through VMware Tools

[[jobs.vms.hyperv]]                     # cbr runs on the Hyper-V host, as administrator
staging_dir = 'D:\cbr-export'           # with room for the largest machine

[[jobs.vms.proxmox]]                    # cbr runs on the Proxmox node, as root
machines = ["*"]                        # its machines and containers
```

* Machines keep running. Each time the disks are read in full, and only new data is uploaded.
  There is no changed block tracking yet, so large machines take as long as the network needs.
* If one machine fails, the others are still saved. The run ends with a warning, the folder of
  that machine gets an `INCOMPLETE.txt`, and no old backup is deleted in that run.
* **VMware:** `cbr` takes a snapshot called `cbr-temporary`, downloads the disks and deletes the
  snapshot, also after an error. If `cbr` is killed, a later run deletes a snapshot older than 12
  hours. It must reach the ESXi hosts on port 443 too, not only the vCenter. The account needs
  the rights to create and remove snapshots and to export (vApp › Export); restoring needs vApp ›
  Import and rights on the datastore, network and resource pool. The free ESXi licence does not
  allow any of this. Independent disks and raw device mappings are not part of snapshots.
* **Restore to VMware:** this makes a new machine that is switched off, and changes no other:

  ```sh
  # or in the dashboard: Restore, choose a backup, Restore machine
  cbr restore-vm -r nas latest --job vms                              # list
  cbr restore-vm -r nas latest web01 --job vms --name web01-restored  # create
  ```

  `--pool`, `--datastore`, `--datacenter` and `--network` choose the place if there are several,
  and `--server` with `--user` restores to another vCenter. Without `cbr`: restore the folder and
  use *Deploy OVF Template* in the vSphere client.
* **Restore to Hyper-V,** on the Hyper-V host as administrator. The new machine gets a new
  identity. The folder needs twice the space of the machine for a moment. An adapter whose switch
  does not exist there stays disconnected, and `cbr` says so:

  ```powershell
  cbr restore-vm -r nas latest web01 --job vms --name web01-restored --folder D:\VMs
  ```
* **Restore to Proxmox,** on a node as root. It gets the next free number and new network
  addresses, unless you give `--id` or `--keep-mac`. Containers need `--storage`:

  ```sh
  cbr restore-vm -r nas latest web01 --job vms --storage local-lvm
  ```
* **How far this is tested:** VMware with VMware's own API simulator and a stand-in server,
  Hyper-V and Proxmox only with stand-in programs. None of them has run against a real system
  yet. Restore one machine as a test before you depend on it.

### Standby copies

A switched-off copy of a VMware machine on a second server is ready in the time it takes to press
*Power on*. After each backup, `cbr` brings the copies up to date from the repository:

```toml
[[jobs.vms.replicate]]
server = "esxi2.example.com"            # better not the server that could fail
user = "root"
password = "${file:/etc/cbr/esxi2.password}"
insecure = true
machines = ["db01"]                     # default: all VMware machines of the job
suffix = "-replica"                     # default
datastore = "local2"                    # also pool, datacenter, network; if there are several
```

* A copy is a complete new machine, made only if a disk changed. The old one is deleted after the
  new one is finished, so the datastore needs room for both. This sends the whole machine each
  time: it suits a daily backup, not a copy every few minutes.
* `cbr` replaces only machines it made itself, which it knows by a line in their notes, and never
  one that is switched on. To keep a copy for good, delete that line.
* **After a failure,** switch the copy on in vSphere. It has the state of the last backup. Make
  sure that the old machine cannot come back at the same time: both have the same address.

### Files from a machine, and instant recovery

Both work on the backup itself, so a large machine does not have to be restored first.

**Single files.** In the dashboard: *Restore*, choose a backup, *Open files*. Or:

```sh
cbr vm-files -r nas latest --job vms                                # machines and disk images
cbr vm-files -r nas latest web01 --job vms                          # its volumes
cbr vm-files -r nas latest web01 disk0-part2/etc --job vms          # a folder
cbr vm-files -r nas latest web01 disk0-part2/etc --target out --job vms   # copy it out
```

* Reads VMware (VMDK), Hyper-V (VHDX), Proxmox (VMA) and raw disks with MBR or GPT partitions and
  LVM, also over several disks. File systems: ext2/3/4, XFS, NTFS and FAT. It needs no root rights.
* Not possible yet: Btrfs, BitLocker, LUKS, thin or striped LVM volumes, Windows dynamic disks,
  Hyper-V machines with checkpoints, and Proxmox containers. Restore the machine for those.
* Links, and files that Windows has compressed, encrypted or moved, are left out and named. Owners
  and permissions are not kept.

**Instant recovery** starts a machine from its backup with QEMU on the computer where `cbr` runs:

```sh
cbr start-vm -r nas latest web01 --job vms --memory 4096            # screen: VNC on port 5930
cbr start-vm -r nas latest web01 --job vms --screenshot boot.png    # does it start? then stop
cbr start-vm -r nas latest web01 --job vms --keep web01             # keep the changes in a folder
cbr start-vm -r nas latest web01 --job vms --keep web01 --merge     # then make complete disks there
```

* The backup is never changed. **What the machine writes is lost when it stops**, unless you add
  `--keep FOLDER`. The same command starts it again with its changes. They need exactly that backup:
  name it by its id instead of `latest`, and do not let it be deleted. `--merge` joins both into
  complete QCOW2 disks for any QEMU or KVM host.
* It has no network unless you add `--network`. The VNC screen has no password, but only this
  computer can reach it. UEFI machines need the package `ovmf`.
* It is fast with KVM on Linux and slow without. Try `--bus scsi` or `virtio` if it finds no disk.
* `cbr serve-disk` offers the disks to other programs over NBD, for example
  `qemu-img convert -O qcow2 nbd://127.0.0.1:10809/disk-0.vmdk web01.qcow2`.
* Tested with Linux disks made by a real kernel, NTFS, and by starting a small Linux. Starting a
  Windows machine has not been tried.

Backups made before 0.10, and Proxmox backups made before 0.11, can be opened too, but each disk is
then read once in full first.

### Boot tests

A restore drill can also start the machines and check that they come up:

```toml
[jobs.vms]
drill_schedule = "@monthly"
[[jobs.vms.boot_test]]
machines = ["web*"]                     # default: all that can be started
port = 22                               # must answer; e.g. 80, 443 or 3389 for Remote Desktop
memory = 4096                           # MiB; also cpus, bus = "scsi" and uefi, as for start-vm
wait_secs = 600                         # default 300
only = true                             # do not restore the files of the job as well
```

* Machines start one after the other with QEMU on the computer where `cbr` runs, **cut off from
  every network**, so they cannot disturb the real ones. The backup is not changed.
* With a `port`, the test passes only if the service in the machine answers. Without one, it only
  fails if the machine finds no system or switches itself off: look at the picture of its screen in
  the dashboard, or in `boot-tests` in `state_dir`.
* A machine with a fixed address needs `address = "192.168.1.10/24"`. Many systems give the network
  card of QEMU another name, and then do not use their fixed address: test without a port there.

### Disks and KVM machines

```toml
[jobs.images]
repository = "nas"
schedule = "0 3 * * SUN"

[[jobs.images.disks]]                   # Linux only; needs root
path = "/dev/vg0/root"                  # disk, partition, logical volume or image file
lvm_snapshot = "5G"                     # LVM: read a snapshot, with this much room for changes

[[jobs.images.machines]]                # KVM/QEMU machines managed by libvirt
name = "web01"
staging_dir = "/var/lib/libvirt/cbr"    # room for all disks of the machine
freeze = true                           # clean file systems; needs the QEMU guest agent
```

* The whole disk is read each time, but only changed data is uploaded.
* A mounted disk is refused unless `lvm_snapshot` or `allow_mounted = true` is set.
* Machines keep running while they are backed up; all disks show the same moment. One that is
  shut off is copied too, and cannot be started meanwhile.
* Restore a disk with
  `cbr cat -r nas latest disks/root.img --job images > /dev/NEW_DISK` (this overwrites the
  target) from a rescue system.
* For a machine, restore `machines/web01/**`. Convert each image to the format its
  `machine.xml` names, e.g. `qemu-img convert -O qcow2 vda.img web01.qcow2`, put it at the path
  given there, and run `virsh define machine.xml`.
* Tested with a real virtual machine and with image files. LVM snapshots and `freeze` are
  tested only with stand-ins or not at all.

### Windows

The setup program does this by itself. To install only the service, take the `.zip` from the
release or build `cbr.exe` with `cargo build --release`, then as administrator:

```powershell
powershell -ExecutionPolicy Bypass -File deploy\install-windows.ps1 -Cbr .\cbr.exe
```

This installs a background task that starts with Windows. The config is
`C:\ProgramData\cbr\cbr.toml`; write paths in single quotes: `sources = ['C:\Users']`.

* `vss = true` reads from a shadow copy, so that files in use are backed up too. It needs an
  administrator and local drives. It does not prepare databases: use a `databases` entry for them.
  If `cbr` is killed, the shadow copy stays; `vssadmin list shadows` shows it.
* Permissions, owners, times, hidden and read-only attributes, long paths, symlinks and folder
  links are kept. Alternate data streams and NTFS encryption are not.
* `C:\Users\anna` appears in a snapshot as `C/Users/anna`. `--target /` restores to the
  original drives. Exclude patterns use forward slashes: `"**/AppData/Local/Temp/**"`.
* SFTP storage works with the OpenSSH client that comes with Windows.
* `cbr` backs up files on Windows, not a bootable system image.

### Web dashboard

```toml
[web]
listen = "127.0.0.1:8484"
# token = "${CBR_WEB_TOKEN}"
```

Start `cbr daemon` (or `cbr daemon --web 127.0.0.1:8484` without the config section)
and open http://127.0.0.1:8484.

![A job's page: recent runs, upload and duration charts, and its settings (example data)](docs/job.png)

* **Jobs**: overall health, jobs that need attention first, each job's recent runs, next run and live progress, and the last
  check of each repository. "Run now" and "Check now" start straight away; a job never runs
  twice at the same time.
* **Job page** (click a job): upload size and duration of the last 30 runs, recent results, and
  its settings in plain words. Hook commands are left out of the settings, but the error of a
  failed hook includes its command, so keep secrets in environment variables or files.
* **Activity**: every run with its result, sizes and messages, filtered by job or result.
* **Emergency**: whether you could recover today, what to improve, and a "Test restore" button for every job.
* **Restore**: opens the newest snapshot of a job. Browse or search its files, go back to older
  versions of the same folder, and choose a separate folder or the original place. The page builds
  the matching `cbr restore` command to run on the server. Snapshots in the activity list link here.

Security defaults:
* It listens on localhost only, unless a `token` is set. Clients then send
  `Authorization: Bearer <token>`, and the page asks for the token once.
* Without a token, requests must carry a local `Host` header, which blocks DNS rebinding.
* Starting a job needs an `X-CBR` header, so other websites cannot trigger jobs.
* Without `manage`, the dashboard shows file names, never file contents, and gives the command for
  a restore. With it, restores go only into a new or empty folder, so nothing can be overwritten.
  Putting files back in their original place stays on the command line.
* The page loads nothing from other servers, and a strict content security policy applies.

#### Other computers

`cbr` can also serve the dashboard encrypted, for the app or a browser on another computer. On the
computer with the backups:

```sh
cbr user password                 # an administrator who can sign in, if there is nobody yet
cbr https --on                    # port 8485; prints the address and a fingerprint
```

Restart `cbr`, and allow port 8485 in the firewall for the computers that need it. In the app on
the other computer choose *Computers*, enter `https://NAME:8485` and compare the fingerprint. The app
asks once; from then on it accepts only that certificate, and says so if another one is shown.
`cbr https` shows the fingerprint again, `cbr https --off` ends it.

* The packages for Linux use the settings in `/etc/cbr`: put `sudo` before the commands. On Windows
  use `& 'C:\Program Files\cbr\cbr.exe' -c C:\ProgramData\cbr\cbr.toml` as administrator.
* A browser warns about the certificate that `cbr` made. With one of your own it does not: set
  `certificate` and `certificate_key` (PEM files) in `[web]`, and restart `cbr` when they are renewed.
* The address for this computer stays as it is. Everyone from outside must sign in.
* Do not open the port to the internet; use a VPN. Two-step sign-in is a good idea anyway.
* A TLS reverse proxy or an SSH tunnel (`ssh -L 8484:127.0.0.1:8484 server`) also works. A proxy
  needs a `token`, because the `Host` header is then no longer local.

#### All computers on one page

One computer can show the backups of all others. On that central computer, switch on the encrypted
address as above. Then choose Setup → Other computers → *Add computers*, or run:

```sh
cbr computers add                 # --count 20 for a link that 20 computers can use
```

Run the command that it prints on each of the others:

```sh
sudo cbr join "https://NAME:8485/#join=..."
```

* *All computers* lists the ones with problems first. Under each you see its jobs and can start them,
  as an operator or administrator. `cbr computers` prints the list, and exits with 1 if one of them
  failed or is silent.
* The computers connect to the central one, about every minute and whenever a job starts or ends. They
  need no open port. What they send: names and results of jobs, sizes, times, the first line of an
  error, and open problems from *Emergency*. A computer with an older `cbr` is marked. Not the names of files, and no passwords.
* The central computer cannot change, restore or read anything on the others. It can only start jobs
  that exist there; `cbr join --watch-only` rules that out too.
* The link has the fingerprint of the central computer's certificate, so nobody can pose as it. It works
  for 7 days. With a certificate of your own, it is checked in the usual way instead.
* You are told about a backup that fails there, and about a computer that has not reported for 2 hours,
  through the [alerts](#alerts-and-reports) of the central computer. `[computers]` changes that:
  `silent_hours = 24`, `0` for never, and `failures = false`.
* `cbr leave` stops the reports. *Remove* on the central computer takes one off the list for good.

| API | |
|---|---|
| `GET /api/computers` | Other computers, with their jobs and state |
| `GET /api/overview` | Jobs (last run, next run, running), repositories, readiness |
| `GET /api/history?limit=N` | Recent job runs, newest first |
| `POST /api/jobs/{name}/run` | Start a job (needs `X-CBR: 1`) |
| `POST /api/jobs/{name}/drill` | Test a restore of the job (needs `X-CBR: 1`) |
| `POST /api/repositories/{name}/check` | Verify a repository (needs `X-CBR: 1`) |
| `GET /api/repositories/{name}/snapshots` | Snapshots of a configured repository |
| `GET /api/repositories/{name}/snapshots/{id}/files?path=DIR` | One folder of a snapshot; `?q=TEXT` searches instead |
| `GET /metrics` | Prometheus metrics (uses the token, if set) |
| `GET /healthz` | Answers `200` while the daemon runs; needs no token |

`/api/history` also accepts `job` and `status` (`success`, `warning`, `failed`).

A useful alert is a job without a recent backup, whatever the reason:
`time() - cbr_job_last_backup_timestamp_seconds > 2 * 86400`. Checks appear as
`check:REPOSITORY`: `cbr_job_last_status{job=~"check:.*"} == 2` means a failed check, and
`drill:JOB` a restore drill. `cbr_computer_last_seen_timestamp_seconds` and
`cbr_computer_failures` are about other computers.

### People, roles and the audit log

The access token opens everything and does not tell people apart. Give each person a name instead,
under Setup → People or on the server:

```sh
cbr user add maria --role operator     # asks for a password
cbr user list                          # also: role, password, reset-two-step, remove
cbr audit                              # who did what; --verify looks for changed lines
```

| Role | May |
|---|---|
| `viewer` | see jobs, results and the names of files in backups |
| `operator` | also start backups, checks and restore drills |
| `restorer` | also restore and download everything that is in the backups |
| `admin` | everything, also settings, people and clearing a ransomware alarm |

* A restorer can write backed-up files into new folders on the server as the user that runs `cbr`.
  Where that is root, give this role only to people you would trust with root.
* **Two-step sign-in:** everyone can switch it on under their name at the top, with any authenticator
  app, and gets eight spare codes. `require_two_step = true` in `[web]` makes it a duty for people;
  the access token is not affected, so keep it locked away.
* After five wrong passwords a name has to wait, first 30 seconds and at most 16 minutes. The access
  token still works then. A sign-in lasts 12 hours, or until `cbr` restarts.
* **Invite someone:** Setup → People → *Invite someone*, or `cbr user invite --role ROLE`, makes a link
  for one person. Whoever opens it chooses a name and a password and is in at once. It works once,
  within 7 days, and as long as the one who made it is an administrator. You can take it back.
* **The first person** only sets a password: in the setup program, in the app, with the link of
  `cbr setup`, or with `cbr user password`. That makes the administrator `admin`; the link also lets you
  choose a name. While there is only one person, the password is enough on this computer. From other
  computers the name is needed too, so that strangers learn nothing.
* **Forgot the password?** On the computer that runs `cbr`: `sudo cbr user password`, on Windows as
  shown under [Other computers](#other-computers). With several people, add the name.
* **Create an account:** people can also ask for one on the sign-in page. It opens nothing until an
  administrator approves it and picks a role, under Setup → People or with `cbr user approve NAME
  --role ROLE`. Requests end after 14 days. `sign_up = false` in `[web]` switches requests off.
* **Only your own domains:** with `sign_up_domains = ["example.com"]` in `[web]`, or Setup → People →
  *New accounts*, only people with a mail address there can create an account. cbr mails them a code,
  which shows that the address is theirs, and they are in at once as `viewer`, or as `sign_up_role`
  says. It needs `[email]`. Invitations and accounts that you make yourself work for everyone. Someone
  who leaves keeps the account until you delete it. Domains where everyone can get an address, such as
  gmail.com, are refused.
* **Keep me signed in** makes it last 30 days, also after a restart. `stay_signed_in_days` in `[web]`
  changes that for everyone at once; `0` takes the choice away. Your account lists the devices where
  you are signed in, and signs out one of them or all others. These sign-ins are in `sessions.json`
  in the state folder, with checksums instead of the keys to them.
* The audit log is `audit.jsonl` in the state folder. It has sign-ins, everything started, restored,
  downloaded or changed in the dashboard, and `cbr user` commands; not other commands. Each line has
  a checksum of the one before, so a changed line shows. Whoever can write the file could still make
  a new one or cut off its end: copy it, or the checksum that `--verify` prints, to another computer.
* Passwords cross the network in plain text unless you use `https_listen` or an SSH tunnel, as above.

## Commands

| Command | Purpose |
|---|---|
| `user add/invite/approve/decline/list/role/password/reset-two-step/remove` | People who may use the dashboard, and their roles |
| `audit` | Who signed in to the dashboard and what they changed |
| `https [--on [ADDRESS] \| --off]` | The dashboard for other computers, encrypted, and its fingerprint |
| `computers [add [--count N] \| remove NAME]` | Other computers that report to this one |
| `join LINK [--watch-only]`, `leave` | Report to a central computer, or stop that |
| `init -r REPO [--no-encryption]` | Create a repository |
| `run JOB... \| --all` | Run jobs now (hooks, backup, retention, copy, notify) |
| `backup -r REPO PATH... [--job N] [-e GLOB]` | Ad-hoc backup |
| `snapshots -r REPO [--job N] [--json]` | List restore points |
| `ls -r REPO SNAP [PREFIX]` | List files in a snapshot |
| `cat -r REPO SNAP PATH [--job N]` | Write one file of a snapshot to standard output |
| `restore -r REPO SNAP -t DIR [-i GLOB]... [--host H] [--verify] [--dry-run] [--no-overwrite]` | Restore everything or selected paths (`-t /` restores in place) |
| `drill JOB... \| --all [--from REPO] [--keep]` | Test restores |
| `ready [--json]` | What is missing for an emergency |
| `recovery-kit [-o DIR] [--with-passwords]`, `restore-key -r REPO FILE` | Prepare for, and recover from, a lost computer |
| `diff -r REPO SNAP1 SNAP2` | Changes between snapshots |
| `trust SNAPSHOT [-r REPO]` | Clear a ransomware alarm: retention may delete older backups again |
| `forget -r REPO --keep-daily 7 ... [--job N] [--prune] [--dry-run]` | Apply retention |
| `prune -r REPO [--dry-run]` | Delete unreferenced data |
| `check -r REPO [--read-data \| --sample PERCENT] [--repair]` | Verify integrity; `--repair` deletes damaged chunks so they are uploaded again |
| `copy --from REPO --to REPO [--job N]` | Replicate snapshots |
| `stats -r REPO` | Size, dedup ratio |
| `validate` | Check the config file |
| `setup` | Make the dashboard ready for managing `cbr` and print its link |
| `server [-r REPO] [--schedule CRON]` | Back up a whole Linux server, see [A whole Linux server](#a-whole-linux-server) |
| `dotfiles [-r REPO] [--home FOLDER] [--schedule CRON]` | Back up dot files and the list of installed programs, see [Dot files](#dot-files) |
| `undelete -r REPO [--before TIME] [--dry-run]` | Bring back a deleted or overwritten repository from old versions in the bucket |
| `report [--send]` | Summary of the last 7 days, printed or mailed |
| `jobs`, `daemon [--web ADDR]`, `history [--job N] [--json]` | Scheduling and dashboard |
| `change-password -r REPO`, `unlock -r REPO [--all]` | Housekeeping |
| `backends`, `completions SHELL` | Supported storage backends, shell completions |

`SNAP` is a snapshot id prefix or `latest`. Paths in snapshots are stored without the
leading `/`, so include patterns look like `home/alice/docs` or `**/*.pdf`.

## Repository format

```text
config                     repository metadata; keys sealed with Argon2id + XChaCha20-Poly1305
data/<xx>/<chunk-id>       deduplicated chunks: [flags][nonce][ciphertext([compression][data])]
trees/<snapshot-id>        encrypted file listing of a snapshot
snapshots/<snapshot-id>    encrypted snapshot header
locks/<lock-id>            backup/copy take shared locks, prune takes an exclusive lock
```

Backups only ever add objects. A snapshot's tree is written before its header, so an
interrupted backup leaves at most some unreferenced chunks, which `prune` removes. On local
disks, SFTP and WebDAV each file is written under `.tmp/` first and then renamed into place.

Locks are renewed while an operation runs. A lock counts as stale once its process is gone
(on the same machine) or after 24 hours without renewal.

### When something is damaged

1. `cbr check -r REPO --read-data` shows what is wrong.
2. `cbr check -r REPO --repair` deletes damaged chunks. Then run the jobs again: data that
   still exists at the source is uploaded again, which also heals older snapshots.
3. `BROKEN` snapshots cannot be read any more. Remove them with
   `cbr forget -r REPO --snapshot ID`. `prune` refuses to work until then, as it cannot
   tell which data they need.
4. If chunks are still `MISSING`, copy the snapshots back from a second repository, if you
   have one.

## Limitations

* Databases, disks and machines are read in full each time; only changed data is uploaded.
* Sparse files are filled in. Restoring ownership, and some attributes such as SELinux labels, needs
  root. Backups made before 0.21 have no labels, and restore hard links as separate files.
* A job never runs twice at the same time on one machine, as long as the daemon and
  `cbr run` use the same `state_dir`.
* The `sftp` backend runs the system `ssh` program, so keys, agents and `~/.ssh/config` work.
  Passwords do not. `ssh_args` adds options, e.g. `"-J jumphost"`.
* An FTP server can keep a truncated chunk if the connection breaks at the wrong moment.
  Prefer SFTP, or verify all data regularly (`check_data_percent = 100`).
* Locks are advisory files, and need a backend that lists new files immediately. Do not
  let versions before 0.2 prune a repository that other machines use: they do not renew
  their locks.

## Development

```sh
cargo build --release         # then: sudo deploy/install-linux.sh, or on a Mac deploy/macos/build-pkg.sh out
cargo test                    # unit, end-to-end, damage/recovery and web API tests
cargo clippy --all-targets
scripts/test-databases.sh     # real database servers, if installed
scripts/test-machine.sh       # a real virtual machine, with libvirt and QEMU
scripts/test-backends.sh      # full lifecycle on real S3, SFTP, WebDAV and FTP servers
```

`test-backends.sh` starts the servers it finds in `PATH` (rclone, SeaweedFS, OpenSSH) in a
temporary directory. Azure, Google Cloud, B2 and the other cloud services are not covered by
automated tests: try a backup, `cbr check --read-data` and a restore before relying on one.

The desktop app is in `desktop/`. On Linux it needs the development files of WebKitGTK 4.1.

The dashboard is plain HTML, CSS and JavaScript in [`src/web/`](src/web/), compiled into
the binary. There is no build step.

## License

Free and open source under [Apache-2.0](LICENSE): use it, read it, change it and share it, also at work.
There is no paid edition, no license key and no limit on computers or data. Help is welcome, see
[CONTRIBUTING.md](CONTRIBUTING.md).

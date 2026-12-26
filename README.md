# Cron Backup and Recovery (`cbr`)

Scheduled, deduplicated, compressed and encrypted backups, written in pure Rust.
`cbr` keeps forever-incremental restore points of files and folders on local disks,
NAS, Amazon S3 and any S3-compatible service, Azure, Google Cloud, Backblaze B2,
SFTP, WebDAV, FTP and more. A built-in cron scheduler runs jobs on their own.

## Features

| Feature | Description |
|---|---|
| **Web dashboard** | `cbr daemon` serves a browser console: job status, next runs, history, restore points and a "Run now" button. |
| **Forever-incremental** | After the first full backup, only changed data is read and uploaded. Files with an unchanged size and mtime are not even re-read. |
| **Global deduplication** | Content-defined chunking (FastCDC, ~1 MiB chunks) dedups across files, snapshots, jobs and machines that share a repository. Chunking, hashing and encryption run on all CPU cores (up to 8). |
| **Compression** | LZ4, used only when it actually shrinks a chunk. |
| **Encryption** | XChaCha20-Poly1305 authenticated encryption. Keys are sealed with an Argon2id password hash. Chunk ids are keyed BLAKE3 hashes, so they reveal nothing about content. |
| **Many storage backends** | Powered by Apache OpenDAL: see `cbr backends`. |
| **Cron scheduling** | `cbr daemon` runs every job on its cron expression and lets running jobs finish when stopped. |
| **Retention (GFS)** | keep-last / hourly / daily / weekly / monthly / yearly per job, with optional automatic prune. |
| **Backup copy (3-2-1)** | Replicate a job's snapshots to an offsite repository. The copy can use a different backend and password, and only missing data is sent. |
| **Restore** | Restore a whole snapshot, or matching paths only, to the original location or anywhere else. Restores are atomic per file, keep permissions, ownership (when run as root), mtimes and symlinks, and skip files that are already up to date. |
| **Verification** | `cbr check` finds missing data. `--read-data` downloads and verifies every chunk, so corruption or tampering is reported. |
| **Job pipeline** | Pre/post hooks (e.g. database dumps), job history, JSON webhook notifications, exit codes for monitoring. |

## Install

```sh
cargo build --release
sudo install -m 755 target/release/cbr /usr/local/bin/cbr
```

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

### Running as a service

```sh
sudo install -m 644 deploy/cbr.service /etc/systemd/system/
sudo systemctl enable --now cbr
journalctl -u cbr -f
```

Put passwords and credentials in `/etc/cbr/cbr.env` (mode 600), for example
`CBR_OFFSITE_PASSWORD=...`.

If you prefer plain cron, skip the daemon and call `cbr run <job>` from crontab.

### Web dashboard

```toml
[web]
listen = "127.0.0.1:8484"
# token = "${CBR_WEB_TOKEN}"
```

Start `cbr daemon` (or `cbr daemon --web 127.0.0.1:8484` without the config section)
and open http://127.0.0.1:8484. The dashboard shows every job's last result, next run,
recent history and each repository's restore points. "Run now" starts a job straight
away; a job never runs twice at the same time.

Security defaults:
* It listens on localhost only, unless a `token` is set. Clients then send
  `Authorization: Bearer <token>`, and the page asks for the token once.
* Without a token, requests must carry a local `Host` header, which blocks DNS rebinding.
* Starting a job needs an `X-CBR` header, so other websites cannot trigger jobs.
* Restores stay on the command line.

For remote access, put it behind a TLS reverse proxy or an SSH tunnel
(`ssh -L 8484:127.0.0.1:8484 server`).

| API | |
|---|---|
| `GET /api/overview` | Jobs (last run, next run, running), repositories |
| `GET /api/history?limit=N` | Recent job runs, newest first |
| `POST /api/jobs/{name}/run` | Start a job (needs `X-CBR: 1`) |
| `GET /api/repositories/{name}/snapshots` | Snapshots of a configured repository |

## Commands

| Command | Purpose |
|---|---|
| `init -r REPO [--no-encryption]` | Create a repository |
| `run JOB... \| --all` | Run jobs now (hooks, backup, retention, copy, notify) |
| `backup -r REPO PATH... [--job N] [-e GLOB]` | Ad-hoc backup |
| `snapshots -r REPO [--job N] [--json]` | List restore points |
| `ls -r REPO SNAP [PREFIX]` | List files in a snapshot |
| `restore -r REPO SNAP -t DIR [-i GLOB]... [--dry-run] [--no-overwrite]` | Restore everything or selected paths (`-t /` restores in place) |
| `diff -r REPO SNAP1 SNAP2` | Changes between snapshots |
| `forget -r REPO --keep-daily 7 ... [--job N] [--prune] [--dry-run]` | Apply retention |
| `prune -r REPO [--dry-run]` | Delete unreferenced data |
| `check -r REPO [--read-data]` | Verify integrity |
| `copy --from REPO --to REPO [--job N]` | Replicate snapshots |
| `stats -r REPO` | Size, dedup ratio |
| `jobs`, `daemon [--web ADDR]`, `history` | Scheduling and dashboard |
| `change-password -r REPO`, `unlock -r REPO [--all]` | Housekeeping |
| `backends` | Supported storage backends |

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
interrupted backup leaves at most some unreferenced chunks, which `prune` removes.

## Limitations

* Files and folders only. There is no image-level, VM or application-aware backup;
  use `pre_command` to dump databases first.
* ACLs and extended attributes are not stored. Permissions, ownership, mtimes and
  symlinks are; restoring ownership to other users needs root. Non-UTF-8 file names
  are stored lossily.
* The job guard works within one process. A `cbr run` from the shell is not stopped
  while the daemon runs the same job, which is harmless but wastes work.
* The `sftp` backend runs the system `ssh` client and works on Unix only. Build with
  `--no-default-features` to leave it out.
* Locks are advisory files: do not run `prune` while another machine is backing up to
  the same repository. cbr refuses to while a live lock exists.

## Development

```sh
cargo test     # unit tests + an end-to-end backup/restore/prune/copy test
```

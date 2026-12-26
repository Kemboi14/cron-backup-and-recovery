# Cron backup and recovery

`cron-backup` backs up a PostgreSQL database and any folders on a schedule.
It also proves each week that the backup restores, and recovers from a backup
when you need it:

- **Backup** (nightly). It dumps the database with its owners, grants and
  roles, and archives your folders. It checks the dump reads back and writes
  checksums.
- **Off-server copy.** Each file is encrypted with [age](https://age-encryption.org)
  before it leaves the machine, then copied with [rclone](https://rclone.org)
  to S3, Backblaze B2, SFTP, Google Drive or any other rclone remote. The
  private key is never on the server, so whoever takes the server cannot read
  the copies.
- **Restore drill** (weekly). It restores the newest backup into a scratch
  database and checks it: checksums, tables, the tables that must not be
  empty, and that the folders and the off-server copy are intact. It records
  how long the restore took, then deletes the scratch database.
- **Recovery** (when you need it). `cron-backup restore` loads a backup into a
  database you name and puts the folders back.
- **Alerts.** `cron-backup check` runs hourly and stays silent while all is
  well. It complains, and cron emails you, when a backup or drill is overdue
  or failed. It can also ping a dead-man's switch such as healthchecks.io,
  which alerts you even if the server dies, and run your own command on any
  failure, for example to send an SMS.

## Contents

| Path | What it is |
|---|---|
| `bin/cron-backup` | The tool (one bash script) |
| `config/backup.conf.example` | Every setting, explained |
| `cron/cron-backup` | The cron schedule: backup 01:30, drill Sunday 03:30, check hourly |
| `systemd/` | The same schedule as systemd timers, if you prefer them to cron |
| `install.sh` | Installs everything on a server |
| `tests/e2e.sh` | End-to-end test against a throwaway PostgreSQL |
| `docs/citramac.md` | Worked example: the Citramac k3s servers |

## Setting up

**1. On your own computer: make the encryption key.** Do this once.

```
age-keygen -o backup.key        # prints "Public key: age1..."
```

Keep `backup.key` safe and **off the server**, in two places, for example a
password manager and an offline USB drive. Without it, the off-server copies
cannot be opened. The public key (`age1…`) is the part that goes on the server.

**2. On the server: install.** Copy this folder to the server (`git clone` or
`scp -r`), then run:

```
sudo bash install.sh            # or: sudo bash install.sh --systemd
```

It installs `cron-backup`, a checked release of `age` (≥ 1.3, which handles
the post-quantum keys `age-keygen` makes) and `rclone`. It also writes
`/etc/cron-backup/backup.conf` and the schedule.

**3. On the server: configure.**

```
echo 'age1…' | sudo tee /etc/cron-backup/myapp.recipients
sudo rclone config               # add a remote called "offsite"
sudo nano /etc/cron-backup/backup.conf
```

Set `NAME`, `DATABASE_URL`, `FOLDERS`, `OFFSITE_REMOTE` and `AGE_RECIPIENTS`.
Give rclone a credential that can **add files but not delete them** (a B2 / S3
key without delete rights, or a bucket with object lock). Then whoever takes
the server cannot also wipe its backups. Set how long the store keeps files
with a lifecycle rule on the bucket.

**4. Test it.**

```
sudo cron-backup run
sudo cron-backup drill
sudo cron-backup status
```

From then on, cron does it every night, and `check` emails root (`MAILTO`
in `/etc/cron.d/cron-backup`) if anything goes wrong. If the server can't send
mail, set `HEARTBEAT_URL` or `ON_FAILURE` instead.

To back up more than one thing, add another config file
(`/etc/cron-backup/other.conf`) and copy the three cron lines with `-c` pointing at it.

## Recovering

**From a backup on the server:**

```
cron-backup list
createdb -h HOST -U postgres myapp_new          # an empty database
cron-backup restore myapp-20261226T013000Z --db postgres://postgres@HOST/myapp_new --files /srv/recovered
```

Restore refuses a database that already has tables, unless you pass `--force`.
Check the result, then point the application at it (or rename the databases).

**From the off-server copy (the server is gone).** Do this on a machine that
holds the private key:

```
rclone copy offsite:my-backups/myapp/myapp-20261226T013000Z ./myapp-20261226T013000Z
cd myapp-20261226T013000Z
for f in *.age; do age -d -i backup.key -o "${f%.age}" "$f" && rm "$f"; done
sha256sum -c SHA256SUMS
```

Put the folder in `BACKUP_ROOT` on the new server and run `cron-backup restore` as above.

Data written after the last backup is lost. With a nightly backup that is up to
24 hours (the RPO). The drill records how long a restore takes (the RTO): see
`cron-backup status`.

Once a quarter, practise the off-server recovery above. It is the one path the
weekly drill cannot test, because the private key is not on the server.

## Commands

```
cron-backup [-c CONFIG] run                     back up now
cron-backup [-c CONFIG] drill [SET]             test-restore the newest (or named) set
cron-backup [-c CONFIG] restore SET --db URL [--files DIR] [--force]
cron-backup [-c CONFIG] check [-v]              exit 1 if overdue or failed
cron-backup [-c CONFIG] status | list
```

The config defaults to `/etc/cron-backup/backup.conf`. Run history is kept in
`/var/lib/cron-backup/<NAME>/history`.

## Try it yourself (on your own computer)

Nothing here touches a real server or database.

```
cd ~/projects/cron-backup-and-recovery
nix develop                    # a shell with PostgreSQL, age and rclone
bash tests/sandbox.sh          # a practice "shop" database, files, key and store
```

The sandbox prints a short list of commands to try in order: back up, look at
the encrypted off-server copy, run a restore drill, then delete the orders and
recover them. Remove it all with `bash tests/sandbox.sh stop`.

## Automated test

```
nix develop -c bash tests/e2e.sh     # ends with "all 21 checks passed"
```

Without Nix, it needs `initdb`, `pg_ctl`, `psql`, `pg_dump`, `pg_restore`,
`createdb`, `age`, `age-keygen` and `rclone` on `PATH`. It starts its own
PostgreSQL on port 55499 and deletes everything afterwards. It covers:

- backup, the encrypted off-server copy and the drill;
- recovery: rows, grants and files come back;
- decrypting the off-server copy with the private key;
- the overdue and failed checks;
- a tampered dump, a missing off-server copy, no key and an unreachable database;
- retention.

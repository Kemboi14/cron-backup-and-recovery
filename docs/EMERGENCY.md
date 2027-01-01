# Emergency plan

**In an emergency right now?** Open `RECOVERY.txt` in your recovery kit and work from top to
bottom. No kit? See [Without a kit](#without-a-kit).

## Before: do this once, about 30 minutes

1. **Put a copy somewhere else.** Give every job a second repository in another building or in
   the cloud (`copy_to`). A backup in the same computer burns with it.
2. **Save the passwords** in a password manager that other people in charge can open too.
   Nobody can open the backups without them, including the makers of `cbr`.
3. **Make the kit:** `cbr recovery-kit`, as the user that runs the backups. If passwords are in
   environment variables, load them first: `set -a; . /etc/cbr/cbr.env; set +a`.
   Print `RECOVERY.txt`, and put the folder on two USB sticks away from the computer.
   `--with-passwords` adds the passwords and key files. Lock such a kit in a safe.
4. **Test restores by themselves:** set `drill_schedule = "@monthly"` on every job.
5. **Get told about failures:** set `webhook_url` in `[general]`.
6. **Run `cbr ready`** until it says "Ready for an emergency." The dashboard shows the same under
   *Emergency*.

## Regularly

| When | What |
|---|---|
| Every week | Look at the dashboard, or let your monitoring run `cbr ready` (exit code 0 ready, 3 could be better, 1 problem) |
| After changing `cbr.toml` or a password | Make a new kit and destroy the old one |
| Every 3 months | `cbr drill --all --from OFFSITE`: tests the copy you would need after a fire |
| Every year | Recover one server on a spare computer with only the kit. Write down how long it takes |

## When it happens

**A file was deleted or broken.** Open *Restore* in the dashboard, pick a snapshot from before,
select the file and run the command it shows. Restore to another folder first.

**The computer is gone.** Follow `RECOVERY.txt` on the new computer. Do not start the `cbr`
service before everything is back.

**Ransomware or a break-in.**
1. Disconnect the network. Do not switch the computer off if someone will investigate it.
2. Stop `cbr` everywhere, so that encrypted files are not backed up and old backups are not removed.
3. From a clean computer, change the passwords and keys of the storage where the backups are.
4. Install a clean system. Restore a snapshot from **before** the attack: `cbr snapshots`
   lists them and marks the first suspicious one with ALARM, and `cbr diff` between two shows what
   changed. Do not run `cbr trust` until you have what you need: it lets old backups be deleted.
5. If the attacker could have read the backup password, start a new repository. Changing the
   password does not lock out someone who copied the key.

An attacker with full control of a computer can also delete the backups that computer can write
to. `cbr` cannot prevent this; the storage must. Use at least one of: object versioning or
object lock at the cloud provider, snapshots on the NAS, or a disk that is unplugged. With object
lock, retention and `prune` can only free space after the lock ends.

**The backups in a bucket were deleted or encrypted too.** If the bucket has object lock or
versioning, the old versions are still there. With new keys, run `cbr undelete -r NAME --before TIME`
with a time before the attack, then `cbr check -r NAME --read-data`. See
[Protection against ransomware](../README.md#protection-against-ransomware).

**A repository is damaged.** Use the copy (`-r OFFSITE`). Then see
[When something is damaged](../README.md#when-something-is-damaged).

**"no repository found here", but the data is there.** The key file is lost. Put it back from the
kit: `cbr restore-key -r NAME keys/NAME.json`. It is checked against the backups first. It needs the
password that was valid when the kit was made.

**The password is lost.** The backups cannot be opened. If a computer still has it (in
`cbr.env`, a password file or `cbr.toml`), copy it from there now. Otherwise start a new repository.

## A Linux server is lost

For a job made with `cbr server`, on Red Hat, SUSE and others. Try this once on a spare or virtual
machine: it has not been proven on every system.

1. Start the new machine from the installation medium of the **same system and version**, in rescue mode
   (Red Hat: *Troubleshooting → Rescue*; SUSE: *More → Rescue System*). Choose UEFI or BIOS as before.
2. Copy `cbr` and the `cbr.toml` of the recovery kit onto it, for example from a USB stick. Get the plan
   of the old server:
   `cbr -c cbr.toml cat -r NAME latest databases/command/system.txt --job server`
3. Make partitions, volumes and file systems like the old ones, and mount them below `/mnt/new`, also
   `/mnt/new/boot` and `/mnt/new/boot/efi`. With the old UUIDs (`mkfs.xfs -m uuid=…`, `mkfs.ext4 -U …`)
   the next steps have less to change.
4. `cbr -c cbr.toml restore -r NAME latest --job server --target /mnt/new`
5. If disks or network cards differ, change `/mnt/new/etc/fstab` and the network settings.
6. Make it start:
   ```sh
   for d in dev proc sys run; do mount --rbind /$d /mnt/new/$d; done
   chroot /mnt/new
   # Red Hat
   dracut -f --regenerate-all && grub2-mkconfig -o /boot/grub2/grub.cfg
   grub2-install /dev/sda          # only with BIOS
   # SUSE
   mkinitrd || dracut -f --regenerate-all; update-bootloader --reinit
   # with SELinux: check all labels at the first start
   touch /.autorelabel
   ```
7. Restart. Then restore the databases from their own backups, before anything uses them.
8. Containers: the backup has their volumes, networks and settings, but no images and no containers. Make
   them again as you did at first, such as with `docker compose up -d`. How each was started is in the plan,
   under *Containers*. Podman still knows the old ones: remove them first with `podman rm --all --force`,
   which keeps named volumes.

**Only some files or settings?** Install a new system, and restore `/etc` and the data into another folder:
`cbr restore -r NAME latest --job server --include etc --target /restored`.

## Without a kit

1. Get `cbr` and create `cbr.toml` with only the `[repositories.NAME]` section: backend, address
   and login of the storage ([examples](../examples/cbr.toml)).
2. `export CBR_PASSWORD='...'`
3. `cbr -c cbr.toml snapshots -r NAME`
4. `cbr -c cbr.toml restore -r NAME latest --job JOB --target /restored`

## What has been proven

An automated test plays this through on Linux and Windows: a computer with its settings is
deleted, the key file in the repository too, and everything comes back from the kit. Dumps
of PostgreSQL, MySQL, MariaDB, MongoDB, Redis and SQLite are drilled and loaded into real servers.
**SAP HANA and SQL Server are not proven**: a drill shows that their files come back exactly,
not that the server accepts them. Recover them once on a test system before you rely on this.

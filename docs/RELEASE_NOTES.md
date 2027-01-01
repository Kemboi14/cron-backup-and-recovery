**cbr 0.21 backs up whole Linux servers,** such as Red Hat Enterprise Linux and SUSE, with one command.

cbr backs up files, databases, disks and virtual machines on Linux, Windows and macOS. Backups are
encrypted, nothing is stored twice, and they go to local disks, servers or cloud storage. You manage it
in its own app or in the browser.

## New in 0.21

* **`sudo cbr server`** backs up a whole Linux server every night: all files on its own disks, also where
  `/var` or `/home` are LVM volumes or Btrfs subvolumes. Network shares, containers, Snapper snapshots and
  caches are left out. Volumes of containers are included, and the emergency plan says how to make the
  containers again.
* **A plan to build it again.** Each backup has the partitions, volumes, network, services, subscription
  and packages of the server. The steps are in the emergency plan, under *A Linux server is lost*.
* **SUSE Linux Enterprise and openSUSE,** with `zypper`, and older servers down to RHEL 7 and SLES 12.
* **SELinux labels and hard links** are kept, from the next backup on.
* **Fewer false warnings.** A file that is deleted while the backup runs no longer counts as one that could
  not be read. A disk that is taken away meanwhile still does.
* **One damaged backup no longer stops copies of the others** to a second place. cbr copies the rest and
  names the damaged one.
* **Less memory** for `prune` and `check` in repositories with many files and backups. `prune` also stops if
  another computer has taken over the repository, such as after a laptop slept for a day.

**Before you update:** nothing changes in your jobs. If one of them has the source `/` and
`one_file_system = true`, check that `/var` and `/home` are in its backups: on servers where these are
volumes of their own, they are not. `cbr server` or `local_only = true` includes them.

A running database still needs its own backup. The steps to rebuild a server are not yet tried on real
hardware: try them once before you depend on them.

## New in 0.20

* **Set a password and continue.** The first time, the Windows setup, the app and the link of `cbr setup`
  ask only for a password. You can show it while you type.
* **The password is enough on this computer,** as long as you are the only person there. From other
  computers cbr still asks for your name too.
* **One password less.** The app on Linux, macOS and Windows signs you in with the password that you have
  just set, and offers to keep you signed in. On Windows you no longer have to run the setup again if you
  skipped the password.
* **Forgot it?** `sudo cbr user password` sets a new one. The sign-in page shows the command for each system.
* **Older Linux servers.** cbr runs on Ubuntu 20.04, RHEL, AlmaLinux and Rocky 8 and newer. The app still
  needs Ubuntu 22.04, Debian 12, or a current Fedora or Arch; elsewhere use a browser.
* **Windows without WebView2,** such as Windows Server: the setup offers to install it for you.

**Before you update:** names, passwords, roles and settings stay as they are. If you are the only person,
the sign-in page now asks for the password alone. The first administrator is called `admin` from now on,
unless you choose a name.

## New in 0.19

* **`cbr dotfiles`** adds a daily backup of the settings in your home folder, such as `.bashrc`, `.config`
  and `.ssh`, without caches. It also saves the list of programs you installed, so that you can install
  them again. Works on Linux, macOS and Windows.
* **macOS 11 or newer,** with Apple and Intel processors, in one file: `cbr-…-macos.pkg`. A Mac can also
  report to a central computer, or be one.
* **Opening it the first time.** The package is not signed, so macOS refuses it at first. Try to open it
  once, then choose *System Settings → Privacy & Security → Open Anyway*.
* **Let cbr read your files.** macOS protects Documents, Desktop and Mail. Under *Privacy & Security →
  Full Disk Access*, add `/Library/cbr/cbr`. Without it, those files are missing from backups. The
  *Emergency* page tells you if this is still to do.
* **Accounts for your own domains.** Under *Setup → People → New accounts* you can let in everyone with a
  mail address at your domain, and nobody else. cbr mails them a code first, so nobody can use the address
  of someone else. It needs e-mail to be set up under *Alerts*.
* **No falling asleep during a backup,** on Macs and on Windows. Closing a laptop still puts it to sleep.
  A backup that was due meanwhile runs after it wakes up.

Each version is tried on macOS 15 and 26, with Apple and Intel processors. Older ones should work, but are
not tried. Neither are whole disks and starting virtual machines on a Mac. Otherwise nothing changes on Linux and Windows.
More is in the README under *On a Mac*.

## New in 0.17

* **Oldest allowed backup.** Say for each job how old its newest backup may get, for example 30 hours
  for a daily one. You are told when it gets older, and again when there is a new one. Set it in the
  job, or with `max_age_hours = 30`. It is off until you set it.
* **One report for all computers.** The mailed report of the central computer now covers the others too,
  the ones with problems first.
* **Old versions are marked** in *All computers*, so you see which ones to update.

## New in 0.16

* **All computers on one page.** Choose one computer as the central one and add the others with one
  command, `cbr join`. The ones with problems come first, and you can start their backups from there.
* **Told when something is wrong elsewhere.** The central computer sends a mail or chat message when a
  backup fails on another computer, or when one has not reported for 2 hours.
* **Failed backups are tried again.** A scheduled backup that fails can run again by itself after
  10 minutes, and you are told only if the last try fails too. New jobs made in the dashboard try twice
  more; for others, set it in the job or with `retries = 2`.

To add computers, run `cbr https --on` on the central one, restart cbr, and choose *Setup → Other
computers → Add computers*. The others connect to it, so they need no open port. The central computer
cannot read, restore or change anything on them. With `cbr join --watch-only` it cannot start backups
either. All of them need cbr 0.16.

**Before you update:** nothing changes by itself. Settings, people, passwords and backups stay as they
are, and no computer reports to another until you add it.

## New in 0.15

* **Invite someone with a link.** Pick a role under *Setup → People → Invite someone*, and send the
  link. It works for one person, within 7 days, and needs no approval afterwards. You can take it back
  at any time. In a terminal: `cbr user invite --role ROLE`.
* **Simpler first start.** The link that `cbr setup` prints now asks for a name and a password, and you
  are the administrator. There is no token to copy.
* **Less typing.** You enter a new password once and can show it, instead of typing it twice.

For people on other computers, switch on the encrypted address first with `cbr https --on`. Otherwise
the link only opens on the computer that runs cbr.

## New in 0.14

* **Create an account on the sign-in page.** New people choose their own name and password. They can
  do nothing until an administrator approves them and picks a role, under *Setup → People* or with
  `cbr user approve NAME --role ROLE`.
* **Easier first start.** If nobody has an account yet, the first person creates the administrator
  account in the browser, with the access token that `cbr setup` prints.
* **Keep me signed in.** Tick it to stay signed in for 30 days, also when `cbr` or the computer
  restarts. Without it, a sign-in ends after 12 hours or at a restart, as before.
* **Your devices.** Your account page shows where you are signed in and when each device was last used.
  Sign out one of them, or all others at once.

### If you come from 0.13 or earlier

Everyone signs in once more, and two things from 0.14 are on by default. To switch them off, change
these in the `[web]` section of `cbr.toml`:

```toml
sign_up = false            # nobody can ask for an account on the sign-in page
stay_signed_in_days = 0    # do not offer "Keep me signed in"; 1 to 365 sets the days
```

## Install or update

| System | What to do |
|---|---|
| Windows | Open `cbr-…-windows-x64-setup.exe` |
| Debian, Ubuntu | `sudo apt install ./cbr_*.deb ./cbr-desktop_*.deb` |
| Fedora | `sudo dnf install ./cbr-*.rpm` |
| RHEL, AlmaLinux, Rocky | `sudo dnf install ./cbr-0*.rpm` |
| SUSE Linux Enterprise | `sudo zypper install --allow-unsigned-rpm ./cbr-0*.rpm` |
| openSUSE | `sudo zypper install --allow-unsigned-rpm ./cbr-*.rpm` |
| Arch | `sudo pacman -U ./cbr-*.pkg.tar.zst` |

Then open *Backup and Recovery* from the menu. On a new computer, set a password: the
Windows setup asks for it, and on Linux and macOS the app does when it first opens. On a server without
the app, run `sudo cbr user password`.

The programs are not signed, so Windows may warn you before the setup starts: choose *More info → Run
anyway*. To check your download first, compare it with `SHA256SUMS`.

## How far it is tested

* **On real systems:** backup and restore of files on Linux and Windows, databases (PostgreSQL,
  MariaDB, Redis, SQLite), S3 storage with object lock on a test server, opening disks made by Linux
  and Windows, and starting a small Linux from its backup.
* **Only against simulators or stand-in programs:** VMware, Hyper-V, Proxmox and SAP HANA. Restore one
  machine as a test before you depend on it.
* **All computers on one page:** joining, reports, alerts and starting backups, with two computers. Not
  yet tried with hundreds.
* **Not included:** changed block tracking, tape, continuous replication, single mailboxes or objects
  from Exchange, Active Directory and Microsoft 365, and changing the settings of many computers at once.

<details>
<summary>Earlier versions</summary>

**0.13**
* Other computers, encrypted: `cbr https --on` lets the app on another computer open this one. `cbr`
  makes its own certificate; the app shows its fingerprint once and then accepts no other.

**0.12**
* Desktop app with its own window, and installers for Windows and Linux.
* People and roles for the dashboard: viewer, operator, restorer and administrator.
* Two-step sign-in with an authenticator app and spare codes.
* Audit log of sign-ins and changes, which shows when a line was altered.
* 0.12.1: on Linux, the app started from the menu finds a `cbr` installed only for your user.

**0.11**
* Ransomware alarm: a backup that suddenly looks encrypted is marked, and older backups are kept.
* Boot tests: restore drills start virtual machines and check that they answer.
* Standby copies of VMware machines on a second server.
* Restore virtual machines to VMware, Hyper-V and Proxmox with one command.
* Open files in machine backups with XFS, and in Proxmox archives.
* Instant recovery can keep the changes a machine makes.

</details>

Backups for Linux and Windows: files, databases, disks and virtual machines, encrypted and without
storing anything twice, to local disks, servers and cloud storage. With its own app, and a dashboard in the browser.

## Install

* **Windows:** open `cbr-…-windows-x64-setup.exe`. It asks for a name and password for the app.
* **Debian, Ubuntu:** `sudo apt install ./cbr_*.deb ./cbr-desktop_*.deb`
* **Fedora:** `sudo dnf install ./cbr-*.rpm`
* **Arch:** `sudo pacman -U ./cbr-*.pkg.tar.zst`

Then open *Backup and Recovery* from the menu. On Linux it asks for a name and password the first
time. `SHA256SUMS` has the checksums. The programs are not signed, so Windows may warn before it
starts the setup: *More info → Run anyway*.

## New in 0.13

* **Other computers, encrypted:** `cbr https --on` lets the app on another computer open this one.
  `cbr` makes its own certificate; the app shows its fingerprint once and then accepts no other.

## Fixed since 0.12.0

* **Linux app:** started from the menu, it now finds a cbr installed only for your user
  (`~/.local/bin`) and signs in by itself.

## New in 0.12

* **Desktop app** with its own window, and installers for Windows and Linux.
* **People and roles** for the dashboard: viewer, operator, restorer and administrator.
* **Two-step sign-in** with an authenticator app and spare codes.
* **Audit log** of sign-ins and changes, which shows when a line was altered.

## New in 0.11

* **Ransomware alarm:** a backup that suddenly looks encrypted is marked, and older backups are kept.
* **Boot tests:** restore drills start virtual machines and check that they answer.
* **Standby copies** of VMware machines on a second server.
* **Restore virtual machines** to VMware, Hyper-V and Proxmox with one command.
* **Open files** in machine backups with XFS, and in Proxmox archives.
* **Instant recovery** can keep the changes a machine makes.

## How far it is tested

* **Tested on real systems:** backup and restore of files on Linux and Windows, databases
  (PostgreSQL, MariaDB, Redis, SQLite), S3 storage with object lock on a test server, opening disks
  made by Linux and Windows, starting a small Linux from its backup.
* **Tested only against simulators or stand-in programs:** VMware, Hyper-V, Proxmox and SAP HANA.
  Restore one machine as a test before you depend on it.
* **Not there:** changed block tracking, tape, continuous replication, single mailboxes or objects
  from Exchange, Active Directory and Microsoft 365, and one dashboard for many computers.

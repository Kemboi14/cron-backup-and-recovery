Backups for Linux and Windows: files, databases, disks and virtual machines, encrypted and without
storing anything twice, to local disks, servers and cloud storage. With a dashboard in the browser.

## Install

* **Linux:** unpack `cbr-…-linux-x64.tar.gz`, then `sudo ./install-linux.sh`
* **Windows:** unpack `cbr-…-windows-x64.zip`, then in PowerShell as administrator
  `.\install-windows.ps1`

`SHA256SUMS` has the checksums. The programs are not signed, so Windows may ask before it starts them.

## New in 0.12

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

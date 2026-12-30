**cbr 0.15 makes signing up as simple as opening a link.** Send someone an invitation: they choose a
name and a password, and they are in.

cbr backs up files, databases, disks and virtual machines on Linux and Windows. Backups are encrypted,
nothing is stored twice, and they go to local disks, servers or cloud storage. You manage it in its own
app or in the browser.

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

### Before you update

Your settings, people, passwords and backups stay as they are. If you come from 0.13 or earlier,
everyone signs in once more, and two things from 0.14 are on by default. To switch them off, change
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
| Arch | `sudo pacman -U ./cbr-*.pkg.tar.zst` |

Then open *Backup and Recovery* from the menu. On a new computer, choose a name and password: the
Windows setup asks for them, and on Linux the app does when it first opens.

The programs are not signed, so Windows may warn you before the setup starts: choose *More info → Run
anyway*. To check your download first, compare it with `SHA256SUMS`.

## How far it is tested

* **On real systems:** backup and restore of files on Linux and Windows, databases (PostgreSQL,
  MariaDB, Redis, SQLite), S3 storage with object lock on a test server, opening disks made by Linux
  and Windows, and starting a small Linux from its backup.
* **Only against simulators or stand-in programs:** VMware, Hyper-V, Proxmox and SAP HANA. Restore one
  machine as a test before you depend on it.
* **Not included:** changed block tracking, tape, continuous replication, single mailboxes or objects
  from Exchange, Active Directory and Microsoft 365, and one dashboard for many computers.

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

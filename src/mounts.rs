//! Which mounted file systems belong to this computer. A server has its data on several of them:
//! `/var` and `/home` are often volumes of their own on Red Hat, and Btrfs subvolumes on SUSE.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The type of a place where systemd mounts something as soon as someone looks there.
pub const ON_DEMAND: &str = "autofs of systemd";

/// Made by the kernel or in memory, of containers, on images, or on other computers.
fn is_foreign(kind: &str) -> bool {
    const FOREIGN: &[&str] = &[
        "proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "ramfs", "cgroup", "cgroup2", "securityfs", "selinuxfs", "pstore", "bpf",
        "tracefs", "debugfs", "configfs", "fusectl", "mqueue", "hugetlbfs", "autofs", "rpc_pipefs", "nfsd", "binfmt_misc", "efivarfs",
        "nsfs", "overlay", "aufs", "squashfs", "iso9660", "udf", "nfs", "nfs4", "cifs", "smb3", "smbfs", "ceph", "glusterfs", "lustre",
        "afs", "9p", "virtiofs", "beegfs", "gpfs", "orangefs", "pvfs2", "panfs", "wekafs", "cvfs", "coda", "ncpfs", "vboxsf", "vmhgfs", "prl_fs",
    ];
    // "fuseblk" is a local disk, such as one with NTFS.
    FOREIGN.contains(&kind) || kind == "fuse" || kind.starts_with("fuse.")
}

/// `\040` is a space, and so on.
fn unescape(bytes: &[u8]) -> Vec<u8> {
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        let code = bytes.get(i + 1..i + 4).and_then(|c| std::str::from_utf8(c).ok()).and_then(|c| u8::from_str_radix(c, 8).ok());
        match code.filter(|_| bytes[i] == b'\\') {
            Some(b) => {
                out.push(b);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    out
}

/// The places in `/proc/self/mountinfo` whose uppermost file system does not belong to this computer,
/// with its type.
fn parse(mountinfo: &[u8]) -> HashMap<PathBuf, String> {
    let mut out = HashMap::new();
    // Bytes, because the name of a place does not have to be UTF-8.
    for line in mountinfo.split(|b| *b == b'\n') {
        // 36 35 98:0 /root /place rw,noatime master:1 - ext3 /dev/root rw
        let mut words = line.split(|b| *b == b' ');
        let (Some(place), Some(_)) = (words.nth(4), words.find(|w| *w == b"-")) else { continue };
        let Some(kind) = words.next().and_then(|k| std::str::from_utf8(k).ok()) else { continue };
        #[cfg(unix)]
        let place = PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(unescape(place)));
        #[cfg(not(unix))]
        let place = PathBuf::from(String::from_utf8_lossy(&unescape(place)).into_owned());
        // The program autofs has the same type. Its places are for shares.
        let by_systemd = kind == "autofs" && words.next().is_some_and(|source| source.starts_with(b"systemd-"));
        // Systems that cannot be written to have one here, and so do extensions of systemd.
        let of_system = kind == "overlay" && ["/etc", "/usr", "/opt"].iter().any(|p| place == Path::new(p));
        // A later line covers an earlier one at the same place.
        if is_foreign(kind) && !of_system {
            out.insert(place, if by_systemd { ON_DEMAND } else { kind }.to_string());
        } else {
            out.remove(&place);
        }
    }
    out
}

/// Where file systems are mounted that do not belong to this computer.
pub fn foreign() -> anyhow::Result<HashMap<PathBuf, String>> {
    if !cfg!(target_os = "linux") {
        anyhow::bail!("`local_only` works on Linux only");
    }
    let data = std::fs::read("/proc/self/mountinfo").map_err(|e| anyhow::anyhow!("reading /proc/self/mountinfo: {e}"))?;
    Ok(parse(&data))
}

/// What systemd mounts at a place on demand. Until then it seems to be no disk at all.
#[derive(Debug, PartialEq)]
pub enum Idle {
    /// A disk of this computer.
    Disk(String),
    /// A share, or something else that does not belong to this computer.
    Foreign,
    /// It may be a disk.
    Unknown,
}

pub fn idle(place: &Path) -> Idle {
    match std::process::Command::new("systemctl").args(["show", "-p", "What", "-p", "Type", "--"]).arg(place).output() {
        Ok(out) => idle_unit(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => Idle::Unknown,
    }
}

fn idle_unit(unit: &str) -> Idle {
    let get = |key: &str| unit.lines().find_map(|l| l.strip_prefix(key)).unwrap_or_default();
    match get("What=") {
        "" => Idle::Unknown,
        disk if disk.starts_with("/dev/") && !is_foreign(get("Type=")) => Idle::Disk(disk.to_string()),
        _ => Idle::Foreign,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_is_not_local() {
        // As on SUSE with Btrfs, and with a share, an automatic mount and a container.
        let text = "\
22 1 0:20 / /proc rw - proc proc rw
60 1 0:34 /@/.snapshots/1/snapshot / rw,relatime - btrfs /dev/sda2 rw
61 60 0:34 /@/var /var rw,relatime shared:3 - btrfs /dev/sda2 rw
62 60 0:34 /@/home /home rw - btrfs /dev/sda2 rw
63 60 8:1 / /boot/efi rw - vfat /dev/sda1 rw
64 60 0:50 / /mnt/my\\040share rw - nfs4 nas:/x rw
65 60 0:51 / /data rw - autofs systemd-1 rw
66 65 8:17 / /data rw - xfs /dev/sdb1 rw
70 60 0:62 / /etc rw - overlay overlay rw,upperdir=/var/lib/overlay/2/etc
72 60 0:64 / /merged rw - overlay overlay rw
71 60 0:63 / /data/gpfs rw - gpfs gpfs1 rw
67 61 0:60 / /var/lib/containers/storage/overlay/1/merged rw - overlay overlay rw
68 60 0:61 / /mnt/sshfs rw - fuse.sshfs me@there: rw
69 60 8:33 / /mnt/usb rw - fuseblk /dev/sdc1 rw
broken line";
        let mut found: Vec<_> = parse(text.as_bytes()).into_keys().map(|p| p.display().to_string()).collect();
        found.sort();
        assert_eq!(found, ["/data/gpfs", "/merged", "/mnt/my share", "/mnt/sshfs", "/proc", "/var/lib/containers/storage/overlay/1/merged"]);
    }

    #[test]
    fn knows_disks_that_are_mounted_on_demand() {
        assert_eq!(idle_unit("What=/dev/disk/by-uuid/12-34\nType=xfs\n"), Idle::Disk("/dev/disk/by-uuid/12-34".into()));
        for other in ["What=nas:/x\nType=nfs4\n", "What=/dev/sr0\nType=iso9660\n", "What=binfmt_misc\nType=binfmt_misc\n"] {
            assert_eq!(idle_unit(other), Idle::Foreign, "{other}");
        }
        for silent in ["What=\nType=\n", ""] {
            assert_eq!(idle_unit(silent), Idle::Unknown);
        }
        let found = parse(b"65 60 0:51 / /data rw - autofs systemd-1 rw\n66 60 0:52 / /net rw - autofs /etc/auto.net rw\n");
        assert_eq!((found[Path::new("/data")].as_str(), found[Path::new("/net")].as_str()), (ON_DEMAND, "autofs"));
    }

    #[cfg(unix)]
    #[test]
    fn a_place_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let found = parse(b"64 60 0:50 / /mnt/caf\xe9 rw - nfs4 nas:/x rw\n");
        assert!(found.contains_key(Path::new(std::ffi::OsStr::from_bytes(b"/mnt/caf\xe9"))), "{found:?}");
    }
}

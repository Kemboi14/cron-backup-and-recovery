//! Which mounted file systems belong to this computer. A server has its data on several of them:
//! `/var` and `/home` are often volumes of their own on Red Hat, and Btrfs subvolumes on SUSE.

use std::collections::HashSet;
use std::path::PathBuf;

/// Made by the kernel or in memory, of containers, on images, or on other computers.
fn is_foreign(kind: &str) -> bool {
    const FOREIGN: [&str; 40] = [
        "proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "ramfs", "cgroup", "cgroup2", "securityfs", "selinuxfs", "pstore", "bpf",
        "tracefs", "debugfs", "configfs", "fusectl", "mqueue", "hugetlbfs", "autofs", "rpc_pipefs", "nfsd", "binfmt_misc", "efivarfs",
        "nsfs", "overlay", "aufs", "squashfs", "iso9660", "udf", "nfs", "nfs4", "cifs", "smb3", "smbfs", "ceph", "glusterfs", "lustre",
        "afs", "9p", "virtiofs",
    ];
    // "fuseblk" is a local disk, such as one with NTFS.
    FOREIGN.contains(&kind) || kind == "fuse" || kind.starts_with("fuse.")
}

/// `\040` is a space, and so on.
fn unescape(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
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

/// The places in `/proc/self/mountinfo` whose uppermost file system does not belong to this computer.
fn parse(mountinfo: &str) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    for line in mountinfo.lines() {
        // 36 35 98:0 /root /place rw,noatime master:1 - ext3 /dev/root rw
        let Some((before, after)) = line.split_once(" - ") else { continue };
        let (Some(place), Some(kind)) = (before.split(' ').nth(4), after.split(' ').next()) else { continue };
        #[cfg(unix)]
        let place = PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(unescape(place)));
        #[cfg(not(unix))]
        let place = PathBuf::from(String::from_utf8_lossy(&unescape(place)).into_owned());
        // A later line covers an earlier one at the same place.
        if is_foreign(kind) {
            out.insert(place);
        } else {
            out.remove(&place);
        }
    }
    out
}

/// Where file systems are mounted that do not belong to this computer.
pub fn foreign() -> anyhow::Result<HashSet<PathBuf>> {
    if !cfg!(target_os = "linux") {
        anyhow::bail!("`local_only` works on Linux only");
    }
    // Not all of it has to be UTF-8.
    let data = std::fs::read("/proc/self/mountinfo").map_err(|e| anyhow::anyhow!("reading /proc/self/mountinfo: {e}"))?;
    Ok(parse(&String::from_utf8_lossy(&data)))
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
67 61 0:60 / /var/lib/containers/storage/overlay/1/merged rw - overlay overlay rw
68 60 0:61 / /mnt/sshfs rw - fuse.sshfs me@there: rw
69 60 8:33 / /mnt/usb rw - fuseblk /dev/sdc1 rw
broken line";
        let mut found: Vec<_> = parse(text).into_iter().map(|p| p.display().to_string()).collect();
        found.sort();
        assert_eq!(found, ["/mnt/my share", "/mnt/sshfs", "/proc", "/var/lib/containers/storage/overlay/1/merged"]);
    }
}

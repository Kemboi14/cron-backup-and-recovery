//! `cbr server`: a job for a whole Linux server, such as Red Hat Enterprise Linux or SUSE: all files on
//! its own disks, and what is needed to build it again on another machine.

use crate::config::{expand_env, Config, JobConfig, RepoConfig};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub const JOB: &str = "server";
/// Every night, if nobody says otherwise.
pub const SCHEDULE: &str = "0 2 * * *";

/// Comes back by itself, or is a copy of something else. The folders themselves stay, with their
/// permissions: a system does not work without `/tmp`.
const AGAIN: &[&str] = &[
    "/tmp/*",
    "/var/tmp/*",
    "/var/cache/apt/archives/*",
    "/var/cache/dnf/*",
    "/var/cache/libdnf5/*",
    "/var/cache/yum/*",
    "/var/cache/zypp/*",
    "/var/cache/PackageKit/*",
    "/var/cache/pacman/pkg/*",
    "/var/lib/systemd/coredump/*",
    // Images and containers, with the lists of them: a list without its images would keep Docker from
    // getting them again. Volumes, networks and settings are kept.
    "/var/lib/docker/overlay2/*",
    "/var/lib/docker/overlay/*",
    "/var/lib/docker/fuse-overlayfs/*",
    "/var/lib/docker/btrfs/*",
    "/var/lib/docker/vfs/*",
    "/var/lib/docker/devicemapper/*",
    "/var/lib/docker/rootfs/*",
    "/var/lib/docker/image/*",
    "/var/lib/docker/containers/*",
    "/var/lib/docker/buildkit/*",
    "/var/lib/containerd/*",
    "/var/lib/containers/storage/overlay/*",
    "/var/lib/containers/storage/overlay-*/*",
    "/var/lib/containers/storage/btrfs/*",
    "/var/lib/containers/storage/btrfs-*/*",
    "/var/lib/containers/storage/vfs/*",
    "/var/lib/containers/storage/vfs-*/*",
    "/var/lib/kubelet/pods/*",
    "/swapfile",
    "/swap.img",
    "/swap/*",
    // Snapper keeps older states of the whole system here.
    "**/.snapshots/*",
    // What a restore drill has just restored, to delete it again.
    "**/cbr-drill-*/*",
    // SAP HANA changes these all the time: only its own backup can be used.
    "/hana/data/*",
    "/hana/log/*",
];

/// The folders of all repositories on this computer, and of `repo`, which may be a path that is not in
/// the config. Of links also the place where the files really are.
pub fn stores(config: &Config, repo: &str) -> Result<Vec<String>> {
    let chosen = config.repository(repo)?;
    let mut out = Vec::new();
    for r in config.repositories.values().chain([&chosen]) {
        out.extend(places(r)?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Where a repository is, if it is on this computer.
fn places(r: &RepoConfig) -> Result<Vec<String>> {
    let (true, Some(root)) = (crate::storage::is_local(&r.backend), r.options.get("root")) else { return Ok(Vec::new()) };
    // Without knowing where it is, it could end up in its own backup.
    let root = expand_env(root).with_context(|| format!("where is the repository in {root}?"))?;
    let root = std::path::absolute(&root)?;
    Ok(vec![real_place(&root).display().to_string(), root.display().to_string()])
}

/// Without links, also if the last folders are not there yet.
fn real_place(path: &Path) -> PathBuf {
    let found = path.ancestors().find_map(|a| Some(a.canonicalize().ok()?.join(path.strip_prefix(a).ok()?)));
    // Joining nothing adds a slash at the end, which this removes.
    found.map_or_else(|| path.to_path_buf(), |p| p.components().collect())
}

/// Patterns for the repositories on this computer as they are now: some were added after the job was
/// made. One that a source of the job names is wanted.
pub fn exclude_stores(config: &Config, job: &JobConfig) -> Vec<String> {
    let named = std::iter::once(&job.repository).chain(&job.copy_to).filter_map(|r| config.repository(r).ok());
    let mut out = Vec::new();
    for r in config.repositories.values().cloned().chain(named) {
        match places(&r) {
            Ok(found) => out.extend(found),
            Err(e) => tracing::warn!("a repository may be in this backup: {e:#}"),
        }
    }
    out.retain(|store| !job.sources.iter().any(|s| s.starts_with(store) || real_place(s).starts_with(store)));
    out.sort();
    out.dedup();
    patterns(&out)
}

fn patterns(stores: &[String]) -> Vec<String> {
    stores.iter().map(|s| crate::dotfiles::literal(Path::new(s))).filter(|s| s.starts_with('/')).map(|s| format!("{s}/*")).collect()
}

/// `stores`: folders of repositories on this computer. A backup must not contain itself.
pub fn exclude(stores: &[String]) -> Vec<String> {
    let mut out: Vec<String> = AGAIN.iter().map(|p| p.to_string()).collect();
    out.extend(patterns(stores));
    out
}

/// Prints how the server is built: disks, volumes, network, services and where its packages come from.
/// Tools that are missing or fail are left out.
pub fn describe() -> String {
    let parts = [
        ("System", "cat /etc/os-release; uname -a; hostnamectl"),
        ("Processor and memory", "lscpu; free -m"),
        ("Disks", "lsblk -o NAME,SIZE,TYPE,FSTYPE,UUID,LABEL,MOUNTPOINT; blkid"),
        // sfdisk of Red Hat 7 cannot read GPT.
        ("Partitions", "for d in $(lsblk -dnpo NAME,TYPE | sed -n 's/  *disk *$//p'); do sfdisk -d $d; parted -sm $d unit s print || sgdisk -p $d; done; lsblk -o NAME,PARTLABEL,PARTUUID"),
        // Only local ones: asking a server that is gone could take forever.
        ("Mounted", "findmnt --real; cat /etc/fstab; df -hlT"),
        // Never with -f /dev/stdout: LVM renames a new file to that name, which replaces the device.
        ("LVM", "pvs; vgs; lvs -a -o +devices; vgcfgbackup >&2; cat /etc/lvm/backup/*"),
        ("Software RAID and multipath", "cat /proc/mdstat; mdadm --detail --scan; multipath -ll"),
        ("Btrfs", "btrfs filesystem show; btrfs subvolume list /; btrfs subvolume get-default /"),
        ("Start", "cat /proc/cmdline; efibootmgr -v; ls /sys/firmware/efi"),
        ("Network", "ip address; ip route; nmcli connection show; cat /etc/resolv.conf"),
        ("Firewall", "firewall-cmd --list-all-zones; nft list ruleset"),
        ("Services that start by themselves", "systemctl list-unit-files --state=enabled --no-pager --no-legend"),
        // To make the containers again: the backup has only their volumes.
        ("Containers", "for c in docker podman; do timeout 60 $c ps -a --no-trunc && timeout 60 $c inspect $(timeout 60 $c ps -aq); done"),
        ("SELinux", "sestatus; semanage export"),
        ("Subscription", "subscription-manager identity; SUSEConnect --status-text"),
        ("Where packages come from", "dnf -C repolist -v || yum -C repolist -v; zypper --no-refresh lr -u"),
        ("Packages with versions", "rpm -qa --qf '%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}\\n' | sort; dpkg-query -W"),
    ];
    let mut script = String::from("PATH=\"$PATH:/usr/sbin:/sbin\"\nexport LC_ALL=C SYSTEMD_PAGER=\n");
    for (title, commands) in parts {
        script += &format!("echo '== {title}'\n( {commands} ) </dev/null 2>/dev/null\necho\n");
    }
    script + "true\n"
}

/// Databases whose files are here. Copied while they change, these files are of no use.
pub fn databases(root: &Path) -> Vec<&'static str> {
    // The packages of the PostgreSQL project have a folder for each version.
    let versions = std::fs::read_dir(root.join("var/lib/pgsql")).into_iter().flatten().flatten();
    let postgres = versions.map(|v| v.path()).any(|v| v.join("data/PG_VERSION").exists());
    [
        ("PostgreSQL", &["var/lib/pgsql/data/PG_VERSION", "var/lib/postgresql"][..]),
        ("MySQL or MariaDB", &["var/lib/mysql/ibdata1"]),
        ("MongoDB", &["var/lib/mongo/WiredTiger", "var/lib/mongodb/WiredTiger"]),
        ("SQL Server", &["var/opt/mssql/data/master.mdf"]),
        ("SAP HANA", &["hana/data", "hana/shared"]),
        ("Oracle", &["etc/oratab"]),
    ]
    .into_iter()
    .filter(|(name, places)| (postgres && *name == "PostgreSQL") || places.iter().any(|p| root.join(p).exists()))
    .map(|(name, _)| name)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_a_server_needs() {
        let set = crate::backup::build_globset(&exclude(&["/mnt/disk/repo [1]".into(), "relative".into()])).unwrap();
        let out = |p: &str| set.is_match(p) || Path::new(p).file_name().is_some_and(|n| set.is_match(n));
        for kept in ["/", "/etc/fstab", "/tmp", "/var/tmp", "/var/lib/mysql/ibdata1", "/home/ann/tmp/x", "/.snapshots", "/mnt/disk", "/mnt/disk/repo [1]", "/hana/shared/x", "/boot/vmlinuz", "/var/lib/docker/volumes/db/_data/x", "/var/lib/docker/image", "/var/lib/containers/storage/volumes/db/_data/x"] {
            assert!(!out(kept), "{kept}");
        }
        for left_out in ["/tmp/x", "/var/lib/cbr/drill/cbr-drill-web/etc", "/.snapshots/1", "/home/.snapshots/7", "/mnt/disk/repo [1]/chunks", "/var/lib/docker/overlay2/ab", "/var/lib/docker/image/overlay2", "/var/lib/docker/containers/ab", "/var/lib/containers/storage/overlay-images/images.json", "/hana/data/HDB"] {
            assert!(out(left_out), "{left_out}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_description_works_here() {
        let out = crate::database::shell_command(&describe()).output().unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("== Disks") && text.contains("== Packages with versions"), "{text}");
        assert!(!describe().contains("/dev/stdout"), "LVM would replace it");
    }

    #[cfg(unix)]
    #[test]
    fn no_repository_is_in_its_own_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(base.join("real")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        std::env::set_var("CBR_TEST_STORE", &base);
        let config: Config = toml::from_str(
            "[repositories.a]\nbackend = \"FS\"\noptions = { root = \"${CBR_TEST_STORE}/link\" }\n[repositories.b]\nbackend = \"s3\"\noptions = { root = \"/in/the/cloud\" }\n",
        )
        .unwrap();
        let place = |name: &str| base.join(name).display().to_string();
        assert_eq!(stores(&config, "a").unwrap(), [place("link"), place("real")]);
        assert_eq!(stores(&config, &place("other")).unwrap(), [place("link"), place("other"), place("real")]);
        // Its folder is made later.
        assert_eq!(stores(&config, &place("link/new/repo")).unwrap(), [place("link"), place("link/new/repo"), place("real"), place("real/new/repo")]);
        // One that came after the job.
        let job = |sources: &str| -> JobConfig { toml::from_str(&format!("repository = \"b\"\nsources = [\"{sources}\"]\ncopy_to = [\"{}\"]", place("copy"))).unwrap() };
        assert_eq!(exclude_stores(&config, &job("/")), [place("copy/*"), place("link/*"), place("real/*")]);
        assert_eq!(exclude_stores(&config, &job(&place("link"))), [place("copy/*")]);
        let unknown: Config = toml::from_str("[repositories.a]\nbackend = \"fs\"\noptions = { root = \"${CBR_TEST_NOT_SET}/x\" }\n").unwrap();
        assert!(stores(&unknown, "a").is_err());
    }

    #[test]
    fn finds_databases() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(databases(tmp.path()).is_empty());
        std::fs::create_dir_all(tmp.path().join("hana/data")).unwrap();
        assert_eq!(databases(tmp.path()), ["SAP HANA"]);
        std::fs::create_dir_all(tmp.path().join("var/lib/pgsql/16/data")).unwrap();
        std::fs::write(tmp.path().join("var/lib/pgsql/16/data/PG_VERSION"), "16").unwrap();
        assert_eq!(databases(tmp.path()), ["PostgreSQL", "SAP HANA"]);
    }
}

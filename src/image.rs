//! Images of whole disks, and of virtual machines managed by libvirt (KVM/QEMU).

use crate::database::Store;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tracing::{info, warn};

/// One `[[jobs.NAME.disks]]` entry: a disk, partition, logical volume or image file.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct DiskConfig {
    pub path: PathBuf,
    /// Name in the snapshot. Default: the last part of `path`.
    pub name: Option<String>,
    /// LVM volumes: read from a temporary snapshot with this much space for changes, e.g. "5G".
    pub lvm_snapshot: Option<String>,
    /// Read the disk although it is mounted. The image may then need a file system repair.
    #[serde(default)]
    pub allow_mounted: bool,
}

/// One `[[jobs.NAME.machines]]` entry: a libvirt virtual machine.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    pub name: String,
    /// Folder with room for all disks of the machine, which QEMU can write to.
    pub staging_dir: PathBuf,
    /// Default: "qemu:///system".
    pub uri: Option<String>,
    /// Freeze the file systems for a moment, for a clean image. Needs the QEMU guest agent.
    #[serde(default)]
    pub freeze: bool,
}

pub(crate) fn safe_name(name: &str) -> String {
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || "._- ".contains(c) { c } else { '_' }).collect();
    if safe.trim_matches(['.', ' ']).is_empty() { "_".into() } else { safe }
}

/// Run a tool and return what it prints.
fn tool(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot start '{program}' (is it installed?)"))?;
    if !out.status.success() {
        bail!("'{program} {}' failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl DiskConfig {
    fn stem(&self) -> String {
        let last = self.path.file_name().map(|n| n.to_string_lossy().into_owned());
        safe_name(self.name.as_deref().unwrap_or(last.as_deref().unwrap_or("disk")))
    }

    pub fn repo_path(&self) -> String {
        format!("disks/{}.img", self.stem())
    }

    pub fn label(&self) -> String {
        format!("Disk {}", self.stem())
    }

    pub fn validate(&self) -> Result<()> {
        if cfg!(windows) {
            bail!("disk images are not available on Windows");
        }
        if !self.path.is_absolute() {
            bail!("the disk path '{}' must be absolute", self.path.display());
        }
        Ok(())
    }

    pub fn dump(&self, store: Store<'_>) -> Result<()> {
        self.dump_inner(store).with_context(|| format!("backing up {}", self.label()))
    }

    fn dump_inner(&self, store: Store<'_>) -> Result<()> {
        info!("backing up {}", self.label());
        let snapshot = match &self.lvm_snapshot {
            Some(size) => Some(LvmSnapshot::create(&self.path, size)?),
            None => None,
        };
        let path = snapshot.as_ref().map_or(self.path.as_path(), |s| s.device.as_path());
        // A Mac shows one disk under several names, so it is not certain what is mounted.
        if cfg!(target_os = "macos") && path.starts_with("/dev") && !self.allow_mounted {
            bail!("{}: make sure that nothing on this disk is mounted, then set `allow_mounted = true`", path.display());
        }
        if snapshot.is_none() && !self.allow_mounted {
            let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
            if let Some(mount) = mounted_at(&std::fs::canonicalize(path)?, &mounts) {
                bail!(
                    "{} is mounted at {mount} and would change while it is read. Unmount it, use \
                     `lvm_snapshot`, or set `allow_mounted = true`",
                    path.display()
                );
            }
        }
        let mut disk = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        if store(&self.repo_path(), &mut disk)? == 0 {
            bail!("the disk is empty");
        }
        Ok(())
    }
}

/// Where a disk, or a partition of it, is mounted for writing.
fn mounted_at(device: &Path, mounts: &str) -> Option<String> {
    let device = device.to_string_lossy();
    mounts.lines().find_map(|line| {
        let mut f = line.split(' ');
        let (source, target, _, options) = (f.next()?, f.next()?, f.next()?, f.next()?);
        if !source.starts_with("/dev/") || options.split(',').any(|o| o == "ro") {
            return None;
        }
        let source = std::fs::canonicalize(source).map_or(source.into(), |p| p.to_string_lossy().into_owned());
        // sda → sda1; nvme0n1 → nvme0n1p1, but sda ↛ sdaa and loop1 ↛ loop10
        let part = source.strip_prefix(device.as_ref())?;
        let ends_in_digit = device.ends_with(|c: char| c.is_ascii_digit());
        let number = if ends_in_digit { part.strip_prefix('p') } else { Some(part) };
        let is_part = number.is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        (part.is_empty() || is_part).then(|| target.to_string())
    })
}

struct LvmSnapshot {
    /// "group/name"
    volume: String,
    device: PathBuf,
}

impl LvmSnapshot {
    fn create(origin: &Path, size: &str) -> Result<LvmSnapshot> {
        let origin = origin.to_str().context("unusable path")?;
        let group = tool("lvs", &["--noheadings", "-o", "vg_name", origin])?.trim().to_string();
        let name = format!("cbr_{}", &crate::repo::Repo::new_snapshot_id()[..12]);
        tool("lvcreate", &["--snapshot", "--name", &name, "--size", size, origin])?;
        let volume = format!("{group}/{name}");
        Ok(LvmSnapshot { device: Path::new("/dev").join(&volume), volume })
    }
}

impl Drop for LvmSnapshot {
    fn drop(&mut self) {
        if let Err(e) = tool("lvremove", &["--force", &self.volume]) {
            warn!("cannot delete the LVM snapshot {}: {e:#}", self.volume);
        }
    }
}

/// Staged images; deleted when dropped.
struct Staged(Vec<PathBuf>);

impl Drop for Staged {
    fn drop(&mut self) {
        for path in &self.0 {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    warn!("cannot delete the staged image {}: {e}", path.display())
                }
                _ => {}
            }
        }
    }
}

/// Stops a libvirt backup that did not come to its end.
struct Job<'a> {
    machine: &'a MachineConfig,
    running: bool,
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        if self.running {
            let _ = self.machine.virsh(&["domjobabort", &self.machine.name]);
        }
    }
}

impl MachineConfig {
    pub fn repo_path(&self) -> String {
        format!("machines/{}", safe_name(&self.name))
    }

    pub fn label(&self) -> String {
        format!("Virtual machine {}", self.name)
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name.starts_with('-') {
            bail!("invalid virtual machine name '{}'", self.name);
        }
        if !self.staging_dir.is_absolute() {
            bail!("the staging_dir of virtual machine '{}' must be absolute", self.name);
        }
        Ok(())
    }

    fn virsh(&self, args: &[&str]) -> Result<String> {
        let uri = self.uri.as_deref().unwrap_or("qemu:///system");
        tool("virsh", &[&["--connect", uri, "--quiet"], args].concat())
    }

    pub fn dump(&self, store: Store<'_>) -> Result<()> {
        self.dump_inner(store).with_context(|| format!("backing up {}", self.label()))
    }

    fn dump_inner(&self, store: Store<'_>) -> Result<()> {
        info!("backing up {}", self.label());
        let name = self.name.as_str();
        let definition = self.virsh(&["dumpxml", "--inactive", "--security-info", name])?;
        let running = matches!(self.virsh(&["domstate", name])?.trim(), "running" | "paused" | "idle");
        let disks = disks_of(&self.virsh(&["domblklist", "--details", name])?);
        if disks.is_empty() {
            bail!("the virtual machine has no disks");
        }
        let id = format!("cbr_{}", &crate::repo::Repo::new_snapshot_id()[..12]);
        let staged = Staged(disks.iter().map(|(target, _)| self.staging_dir.join(format!("{id}_{target}.img"))).collect());
        if running {
            self.copy_running(&disks, &staged.0)?;
        } else {
            // qemu-img locks the images, so the machine cannot start and change them meanwhile.
            for ((_, source), copy) in disks.iter().zip(&staged.0) {
                tool("qemu-img", &["convert", "-O", "raw", source, copy.to_str().context("unusable staging_dir")?])?;
            }
        }
        let base = self.repo_path();
        store(&format!("{base}/machine.xml"), &mut definition.as_bytes())?;
        for ((target, _), copy) in disks.iter().zip(&staged.0) {
            let mut file = std::fs::File::open(copy).with_context(|| format!("reading {}", copy.display()))?;
            store(&format!("{base}/{target}.img"), &mut file)?;
            drop(file);
            let _ = std::fs::remove_file(copy); // frees space early
        }
        Ok(())
    }

    /// All disks as they are at one moment, while the machine keeps running.
    fn copy_running(&self, disks: &[(String, String)], copies: &[PathBuf]) -> Result<()> {
        let name = self.name.as_str();
        let mut xml = String::from("<domainbackup mode='push'><disks>");
        for ((target, _), copy) in disks.iter().zip(copies) {
            let copy = copy.to_str().filter(|p| !p.contains(['\'', '&', '<'])).context("unusable staging_dir")?;
            xml += &format!("<disk name='{target}' type='file' backup='yes'><target file='{copy}'/><driver type='raw'/></disk>");
        }
        // Disks that are not listed, such as CD drives, are left out.
        xml += "</disks></domainbackup>";
        let file = std::env::temp_dir().join(format!("cbr-{}.xml", crate::repo::Repo::new_snapshot_id()));
        std::fs::write(&file, xml)?;
        let _file = Staged(vec![file.clone()]);

        if self.freeze {
            self.virsh(&["domfsfreeze", name]).context("cannot freeze the file systems (is the guest agent running?)")?;
        }
        let begun = self.virsh(&["backup-begin", name, &file.to_string_lossy()]);
        if self.freeze {
            // The image shows the moment at which the backup began.
            if let Err(e) = self.virsh(&["domfsthaw", name]) {
                let _ = self.virsh(&["domfsthaw", name]);
                warn!("thawing the file systems of '{name}': {e:#}");
            }
        }
        begun?;
        let mut job = Job { machine: self, running: true };
        loop {
            let state = self.virsh(&["domjobinfo", name])?;
            if job_type(&state) == "None" {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        job.running = false;
        let result = self.virsh(&["domjobinfo", name, "--completed", "--keep-completed"])?;
        if job_type(&result) != "Completed" {
            bail!("libvirt did not finish the copy (job type '{}'); see the libvirt log", job_type(&result));
        }
        Ok(())
    }
}

fn job_type(info: &str) -> &str {
    info.lines().find_map(|l| l.strip_prefix("Job type:")).map_or("unknown", str::trim)
}

/// Name and source of each disk in the output of `virsh domblklist --details`.
fn disks_of(list: &str) -> Vec<(String, String)> {
    list.lines()
        .filter_map(|line| {
            let mut rest = line.trim_start();
            let mut next = || {
                let (word, tail) = rest.split_once(char::is_whitespace)?;
                rest = tail.trim_start();
                Some(word)
            };
            let (_type, device, target) = (next()?, next()?, next()?);
            let source = rest.trim_end();
            (device == "disk" && source != "-" && !source.is_empty()).then(|| (target.to_string(), source.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_mounted_disks() {
        let mounts = "/dev/sdx1 / ext4 rw,relatime 0 0\n/dev/nvme9n1p2 /data xfs rw 0 0\n/dev/sdy /ro ext4 ro 0 0\nproc /proc proc rw 0 0\n/dev/loop91 /l ext4 rw 0 0\n";
        let at = |d: &str| mounted_at(Path::new(d), mounts);
        assert_eq!(at("/dev/sdx").as_deref(), Some("/"));
        assert_eq!(at("/dev/sdx1").as_deref(), Some("/"));
        assert_eq!(at("/dev/nvme9n1").as_deref(), Some("/data"));
        for free in ["/dev/sdy", "/dev/sd", "/dev/loop9", "/dev/nvme9n1p1"] {
            assert_eq!(at(free), None, "{free}");
        }
    }

    #[test]
    fn reads_disk_lists() {
        let list = " Type   Device   Target   Source\n--------\n file   disk     vda      /vm/a b.qcow2\n file   cdrom    sda      -\n block  disk     vdb      /dev/vg/x\n";
        let expected = [("vda".to_string(), "/vm/a b.qcow2".to_string()), ("vdb".into(), "/dev/vg/x".into())];
        assert_eq!(disks_of(list), expected);
    }
}

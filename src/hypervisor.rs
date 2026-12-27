//! Backup of all or some virtual machines of a hypervisor: VMware vSphere, Hyper-V, Proxmox VE.
//! One machine that fails does not stop the others.

use crate::backup::{Problem, Report};
use crate::database::Store;
use crate::image::safe_name;
use crate::vsphere::{Client, Login};
use anyhow::{anyhow, bail, Context, Result};
use globset::GlobBuilder;
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use tracing::{info, warn};

fn all() -> Vec<String> {
    vec!["*".into()]
}

fn yes() -> bool {
    true
}

/// One `[[jobs.NAME.vsphere]]` entry: a vCenter or an ESXi host.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct VsphereConfig {
    pub server: String,
    pub user: String,
    /// May be `${ENV_VAR}` or `${file:PATH}`.
    pub password: String,
    /// Certificate (PEM) that signed the one of the server.
    pub ca_file: Option<PathBuf>,
    /// Accept any certificate.
    #[serde(default)]
    pub insecure: bool,
    /// Names; `*` and `?` stand for any letters. Default: all, also ones that are added later.
    #[serde(default = "all")]
    pub machines: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Let VMware Tools bring the file systems to rest, for a clean image.
    #[serde(default = "yes")]
    pub quiesce: bool,
}

/// One `[[jobs.NAME.hyperv]]` entry.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct HypervConfig {
    #[serde(default = "all")]
    pub machines: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Folder with room for the largest machine.
    pub staging_dir: PathBuf,
}

/// One `[[jobs.NAME.proxmox]]` entry.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProxmoxConfig {
    #[serde(default = "all")]
    pub machines: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// A machine as far as choosing it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guest {
    pub name: String,
    pub id: String,
    pub running: bool,
    /// Bytes; 0 = not known.
    pub size: u64,
}

fn matcher(pattern: &str) -> Result<globset::GlobMatcher> {
    let glob = GlobBuilder::new(pattern).case_insensitive(true).build();
    Ok(glob.with_context(|| format!("invalid pattern '{pattern}'"))?.compile_matcher())
}

fn check_patterns(machines: &[String], exclude: &[String]) -> Result<()> {
    if machines.is_empty() {
        bail!("`machines` is empty; leave it out to back up all");
    }
    machines.iter().chain(exclude).try_for_each(|p| matcher(p).map(|_| ()))
}

/// A name given in full also matches when it contains characters that are special in patterns.
fn matches(pattern: &str, name: &str) -> Result<bool> {
    Ok(pattern == name || matcher(pattern)?.is_match(name))
}

/// Position and folder name of each machine, and patterns without a match.
type Choice = (Vec<(usize, String)>, Vec<String>);

/// The positions of the chosen machines with a folder name for each, and patterns without a match.
fn choose(guests: &[Guest], machines: &[String], exclude: &[String]) -> Result<Choice> {
    let mut chosen = Vec::new();
    let mut unused = Vec::new();
    for p in machines {
        let mut any = false;
        for (i, g) in guests.iter().enumerate() {
            if matches(p, &g.name)? {
                any = true;
                if !chosen.contains(&i) {
                    chosen.push(i);
                }
            }
        }
        if !any {
            unused.push(p.clone());
        }
    }
    let mut out = Vec::new();
    for i in chosen {
        let mut skip = false;
        for p in exclude {
            skip |= matches(p, &guests[i].name)?;
        }
        if !skip {
            let folder = |g: &Guest| safe_name(&g.name).to_lowercase();
            // Counted among all machines, so that a name does not depend on the choice.
            let shared = guests.iter().filter(|g| folder(g) == folder(&guests[i])).count() > 1;
            let name = safe_name(&guests[i].name);
            out.push((i, if shared { format!("{name} ({})", safe_name(&guests[i].id)) } else { name }));
        }
    }
    Ok((out, unused))
}

/// Back up the chosen machines one after the other with `one(index, folder, store)`, which
/// returns notes about things that went wrong but did not stop it.
fn each(
    base: &str,
    guests: &[Guest],
    (machines, exclude): (&[String], &[String]),
    store: Store<'_>,
    report: Report<'_>,
    mut one: impl FnMut(usize, &str, Store<'_>) -> Result<Vec<String>>,
) -> Result<()> {
    let (chosen, unused) = choose(guests, machines, exclude)?;
    if chosen.is_empty() {
        bail!("no virtual machine matches: {}", machines.join(", "));
    }
    for p in unused {
        report(Problem { text: format!("no virtual machine matches '{p}'"), incomplete: true })?;
    }
    let mut failed = Vec::new();
    let count = chosen.len();
    for (i, folder) in chosen {
        let name = &guests[i].name;
        let dir = format!("{base}/{folder}");
        info!("backing up virtual machine {name}");
        match one(i, &dir, &mut *store) {
            Ok(notes) => {
                for n in notes {
                    report(Problem { text: format!("{name}: {n}"), incomplete: false })?;
                }
            }
            Err(e) => {
                let text = format!("virtual machine {name} was not backed up: {e:#}");
                // Fails if the whole backup was stopped.
                report(Problem { text: text.clone(), incomplete: true })?;
                store(&format!("{dir}/INCOMPLETE.txt"), &mut format!("Do not restore from this folder. Use an older backup.\n\n{text}\n").as_bytes())?;
                failed.push(text);
            }
        }
    }
    if failed.len() == count {
        bail!("{}", failed.join("; "));
    }
    Ok(())
}

// ---- VMware vSphere ------------------------------------------------------

fn guest(m: &crate::vsphere::Machine) -> Guest {
    Guest { name: m.name.clone(), id: m.id().into(), running: m.running, size: m.size }
}

impl VsphereConfig {
    pub fn login(&self) -> Login {
        Login { server: self.server.clone(), user: self.user.clone(), password: self.password.clone(), ca_file: self.ca_file.clone(), insecure: self.insecure, ..Default::default() }
    }

    pub fn repo_path(&self) -> String {
        format!("vsphere/{}", safe_name(&self.server))
    }

    pub fn label(&self) -> String {
        format!("VMware {} ({})", self.server, self.machines.join(", "))
    }

    pub fn validate(&self) -> Result<()> {
        self.login().validate()?;
        check_patterns(&self.machines, &self.exclude)
    }

    pub fn dump(&self, store: Store<'_>, report: Report<'_>) -> Result<()> {
        let handle = tokio::runtime::Handle::current();
        let mut work = || {
            let client = Arc::new(handle.block_on(Client::login(&self.login()))?);
            let result = handle.block_on(client.machines()).and_then(|mut machines| {
                machines.retain(|m| !m.is_replica());
                let guests: Vec<Guest> = machines.iter().map(guest).collect();
                each(&self.repo_path(), &guests, (&self.machines, &self.exclude), store, report, |i, dir, store| {
                    client.backup(&machines[i], self.quiesce, dir, store)
                })
            });
            handle.block_on(client.logout());
            result
        };
        work().with_context(|| format!("backing up VMware {}", self.server))
    }
}

/// The machines on a server, for choosing some.
pub async fn vsphere_guests(login: &Login) -> Result<Vec<Guest>> {
    Ok(crate::vsphere::list(login).await?.iter().map(guest).collect())
}

// ---- Hyper-V -------------------------------------------------------------

/// Run PowerShell. Values go through the environment, where nothing in them can be a command.
fn powershell(script: &str, vars: &[(&str, &str)]) -> Result<String> {
    let script = format!("$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; {script}");
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .output()
        .context("cannot start PowerShell. Hyper-V machines are backed up by cbr on the Hyper-V host itself")?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        bail!("{}", text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(600).collect::<String>());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn hyperv_guests() -> Result<Vec<Guest>> {
    let list = powershell(
        "foreach ($v in Get-VM) { \"$($v.Id)`t$($v.State)`t$(($v.HardDrives | Get-Item -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum)`t$($v.Name)\" }",
        &[],
    )
    .context("asking Hyper-V for its machines (this needs an administrator)")?;
    Ok(list
        .lines()
        .filter_map(|l| {
            let mut f = l.trim_end().splitn(4, '\t');
            let (id, state, size, name) = (f.next()?, f.next()?, f.next()?, f.next()?);
            Some(Guest { name: name.into(), id: id.into(), running: state == "Running", size: size.parse().unwrap_or(0) })
        })
        .collect())
}

/// A folder of our own that is deleted when dropped.
struct Staging(PathBuf);

impl Staging {
    fn create(parent: &Path) -> Result<Staging> {
        let dir = parent.join(format!("cbr-{}", &crate::repo::Repo::new_snapshot_id()[..12]));
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Staging(dir))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            warn!("cannot delete {}: {e}", self.0.display());
        }
    }
}

impl HypervConfig {
    pub fn repo_path(&self) -> String {
        "hyperv".into()
    }

    pub fn label(&self) -> String {
        format!("Hyper-V ({})", self.machines.join(", "))
    }

    pub fn validate(&self) -> Result<()> {
        if !self.staging_dir.is_absolute() {
            bail!("the staging_dir for Hyper-V must be a full path");
        }
        check_patterns(&self.machines, &self.exclude)
    }

    pub fn dump(&self, store: Store<'_>, report: Report<'_>) -> Result<()> {
        let guests = hyperv_guests()?;
        each(&self.repo_path(), &guests, (&self.machines, &self.exclude), store, report, |i, dir, store| self.export(&guests[i], dir, store).map(|()| Vec::new()))
            .context("backing up Hyper-V")
    }

    fn export(&self, g: &Guest, dir: &str, store: Store<'_>) -> Result<()> {
        let staging = Staging::create(&self.staging_dir)?;
        let to = staging.0.to_str().context("unusable staging_dir")?;
        // Hyper-V asks the guest to bring its file systems to rest (production checkpoint).
        powershell(
            "$v = Get-VM -Id $env:CBR_VM; if ($v.State -eq 'Running') { Export-VM -VM $v -Path $env:CBR_TO -CaptureLiveState CaptureDataConsistentState } else { Export-VM -VM $v -Path $env:CBR_TO }",
            &[("CBR_VM", &g.id), ("CBR_TO", to)],
        )
        .context("Export-VM")?;
        // The export is in a folder with the name of the machine.
        let root = match std::fs::read_dir(&staging.0)?.collect::<std::io::Result<Vec<_>>>()?.as_slice() {
            [one] if one.path().is_dir() => one.path(),
            _ => staging.0.clone(),
        };
        let mut disks = 0;
        for entry in walkdir::WalkDir::new(&root).sort_by_file_name() {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path().strip_prefix(&root)?.to_str().context("unusable file name")?.replace('\\', "/");
            disks += usize::from(crate::guest::is_image(&path) || path.to_lowercase().ends_with(".vhd"));
            store(&format!("{dir}/{path}"), &mut std::fs::File::open(entry.path())?)?;
        }
        if disks == 0 {
            bail!("the export contains no disk");
        }
        Ok(())
    }
}

// ---- Proxmox VE ----------------------------------------------------------

struct ProxmoxGuest {
    guest: Guest,
    container: bool,
}

fn proxmox_list(json: &str, node: &str) -> Result<Vec<ProxmoxGuest>> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).context("unexpected answer from pvesh")?;
    let mut out: Vec<ProxmoxGuest> = list
        .iter()
        // vzdump only reads machines of its own node.
        .filter(|v| v["node"] == node && v["template"].as_i64().unwrap_or(0) == 0)
        .filter_map(|v| {
            let id = v["vmid"].as_u64()?.to_string();
            Some(ProxmoxGuest {
                guest: Guest { name: v["name"].as_str().unwrap_or(&id).into(), running: v["status"] == "running", size: v["maxdisk"].as_u64().unwrap_or(0), id },
                container: v["type"] == "lxc",
            })
        })
        .collect();
    out.sort_by_key(|g| g.guest.name.to_lowercase());
    Ok(out)
}

fn proxmox_all() -> Result<Vec<ProxmoxGuest>> {
    let out = Command::new("pvesh")
        .args(["get", "/cluster/resources", "--type", "vm", "--output-format", "json"])
        .stdin(Stdio::null())
        .output()
        .context("cannot start pvesh. Proxmox machines are backed up by cbr on the Proxmox node itself, as root")?;
    if !out.status.success() {
        bail!("pvesh failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let host = crate::repo::hostname();
    proxmox_list(&String::from_utf8_lossy(&out.stdout), host.split('.').next().unwrap_or(&host))
}

pub fn proxmox_guests() -> Result<Vec<Guest>> {
    Ok(proxmox_all()?.into_iter().map(|g| g.guest).collect())
}

/// Output of a program. Reading fails at the end if the program did.
struct Output {
    child: Child,
    errors: Option<std::thread::JoinHandle<String>>,
    done: bool,
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.child.stdout.as_mut().expect("piped").read(buf)?;
        if n == 0 && !buf.is_empty() && !self.done {
            self.done = true;
            let status = self.child.wait()?;
            if !status.success() {
                let text = self.errors.take().and_then(|t| t.join().ok()).unwrap_or_default();
                return Err(std::io::Error::other(anyhow!("vzdump failed ({status}): {text}")));
            }
        }
        Ok(n)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if !self.done {
            // vzdump removes its snapshot when its output is closed. Killing it would not let it.
            drop(self.child.stdout.take());
            let _ = self.child.wait();
        }
    }
}

impl ProxmoxConfig {
    pub fn repo_path(&self) -> String {
        "proxmox".into()
    }

    pub fn label(&self) -> String {
        format!("Proxmox ({})", self.machines.join(", "))
    }

    pub fn validate(&self) -> Result<()> {
        check_patterns(&self.machines, &self.exclude)
    }

    pub fn dump(&self, store: Store<'_>, report: Report<'_>) -> Result<()> {
        let list = proxmox_all()?;
        let guests: Vec<Guest> = list.iter().map(|g| g.guest.clone()).collect();
        each(&self.repo_path(), &guests, (&self.machines, &self.exclude), store, report, |i, dir, store| {
            let id = &guests[i].id;
            let mut child = Command::new("vzdump")
                .args([id.as_str(), "--stdout", "1", "--mode", "snapshot", "--compress", "0"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("cannot start vzdump")?;
            let mut stderr = child.stderr.take().expect("piped");
            let errors = std::thread::spawn(move || {
                let mut all = Vec::new();
                let _ = stderr.read_to_end(&mut all);
                let all = String::from_utf8_lossy(&all);
                let bad: Vec<&str> = all.lines().filter(|l| l.contains("ERROR") || l.contains("error")).collect();
                bad.join("; ").chars().take(600).collect()
            });
            // qmrestore and pct look at the file name.
            let name = if list[i].container { format!("vzdump-lxc-{id}.tar") } else { format!("vzdump-qemu-{id}.vma") };
            let mut output = crate::vma::Indexer::new(Output { child, errors: Some(errors), done: false });
            let size = store(&format!("{dir}/{name}"), &mut output)?;
            if let Some(table) = output.table() {
                store(&format!("{dir}/{name}.table"), &mut &table[..])?;
            }
            if size == 0 {
                bail!("vzdump sent nothing");
            }
            Ok(Vec::new())
        })
        .context("backing up Proxmox")
    }
}

// ---- creating machines again ---------------------------------------------

/// Where a Proxmox machine goes. Unset: where it was before.
#[derive(Debug, Default)]
pub struct ProxmoxPlace {
    /// Default: the next free number.
    pub id: Option<u32>,
    pub storage: Option<String>,
    /// Keep the network addresses (MAC) of the old machine.
    pub keep_mac: bool,
}

fn command(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().with_context(|| format!("cannot start {program}. Run this on the Proxmox node, as root"))?;
    if !out.status.success() {
        bail!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().trim_matches('"').to_string())
}

/// Size of the main disk of a container in GiB, from the settings near the beginning of its archive.
fn container_size(archive: &mut dyn Read) -> Option<u64> {
    let mut seen = 0;
    while seen < 16 << 20 {
        let mut h = [0; 512];
        archive.read_exact(&mut h).ok()?;
        let field = |r: std::ops::Range<usize>| String::from_utf8_lossy(&h[r]).trim_matches(['\0', ' ']).to_string();
        let size = u64::from_str_radix(&field(124..136), 8).ok()?;
        let padded = size.checked_next_multiple_of(512)?;
        if field(0..100).trim_start_matches("./") == "etc/vzdump/pct.conf" {
            let mut text = String::new();
            archive.take(size.min(1 << 20)).read_to_string(&mut text).ok()?;
            let root = text.lines().take_while(|l| !l.starts_with('[')).find_map(|l| l.strip_prefix("rootfs:"))?.to_string();
            let size = root.split(',').find_map(|p| p.trim().strip_prefix("size="))?.to_string();
            let (number, unit) = size.split_at(size.find(|c: char| !c.is_ascii_digit())?);
            let number: u64 = number.parse().ok()?;
            return Some(match unit {
                "T" => number * 1024,
                "G" => number,
                "M" => number.div_ceil(1024),
                _ => return None,
            });
        }
        std::io::copy(&mut archive.take(padded), &mut std::io::sink()).ok()?;
        seen += 512 + padded;
    }
    None
}

/// Create a Proxmox machine or container from its backup. Returns its number. Blocks.
pub fn restore_proxmox(archive: crate::disk::Shared, container: bool, name: Option<&str>, place: &ProxmoxPlace) -> Result<String> {
    if let Some(n) = name {
        if n.is_empty() || n.len() > 63 || n.starts_with('-') || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
            bail!("a name on Proxmox can have letters, digits, '-' and '.'");
        }
    }
    let wanted = place.id.map(|id| id.to_string());
    let mut ask = vec!["get", "/cluster/nextid"];
    if let Some(id) = &wanted {
        ask.extend(["--vmid", id]); // fails if it is taken
    }
    let id = command("pvesh", &ask).context("choosing a number for the new machine")?;
    let mut args: Vec<String> = if container { vec!["restore".into(), id.clone(), "-".into()] } else { vec!["-".into(), id.clone()] };
    if !place.keep_mac {
        args.extend(["--unique".into(), "1".into()]);
    }
    if container {
        let storage = place.storage.as_deref().context("name the storage for the container with --storage, e.g. local-lvm")?;
        // Proxmox cannot look into a stream for this.
        let size = container_size(&mut std::io::BufReader::new(crate::disk::Cursor::new(archive.clone())))
            .context("the backup does not say how big the disk of the container is; restore the .tar file and use pct restore")?;
        args.extend(["--rootfs".into(), format!("{storage}:{size}")]);
        if let Some(n) = name {
            args.extend(["--hostname".into(), n.into()]);
        }
    } else if let Some(s) = &place.storage {
        args.extend(["--storage".into(), s.clone()]);
    }
    let program = if container { "pct" } else { "qmrestore" };
    let mut child = Command::new(program).args(&args).stdin(Stdio::piped()).spawn().with_context(|| format!("cannot start {program}. Run this on the Proxmox node, as root"))?;
    let mut input = child.stdin.take().expect("piped");
    let mut from = crate::disk::Cursor::new(archive);
    let mut buffer = vec![0; 1 << 20];
    let sent = loop {
        match from.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if let Err(e) = std::io::Write::write_all(&mut input, &buffer[..n]) {
                    break Err(anyhow!("{program} stopped reading: {e}"));
                }
            }
            Err(e) => break Err(anyhow!("reading the backup: {e}")),
        }
    };
    drop(input);
    let status = child.wait()?;
    sent.and_then(|()| if status.success() { Ok(()) } else { Err(anyhow!("{program} failed ({status}); its messages are above")) })
        .with_context(|| format!("machine {id} is not usable; delete it if it exists"))?;
    if let (Some(n), false) = (name, container) {
        command("qm", &["set", &id, "--name", n]).with_context(|| format!("machine {id} was created, but not renamed"))?;
    }
    Ok(id)
}

/// Create a Hyper-V machine from its backup, with a new identity, in `folder`. Returns what
/// Hyper-V had to change. For a thread that may block.
pub fn restore_hyperv(repo: &Arc<crate::repo::Repo>, tree: &crate::model::Tree, saved: &crate::guest::Saved, name: &str, folder: &Path) -> Result<String> {
    if !folder.is_absolute() {
        bail!("--folder must be a full path");
    }
    if name.trim().is_empty() || name.len() > 100 {
        bail!("the name of the new machine must have 1 to 100 characters");
    }
    powershell("if (Get-VM | Where-Object Name -eq $env:CBR_NAME) { throw 'there is already a machine with this name. Choose another one with --name' }", &[("CBR_NAME", name)])
        .context("asking Hyper-V for its machines (this needs an administrator)")?;
    let below = format!("{}/", saved.path);
    let files: Vec<_> = tree.nodes.iter().filter(|n| n.kind == crate::model::NodeKind::File && n.path.starts_with(&below)).collect();
    let size: u64 = files.iter().map(|n| n.size).sum();
    let home = folder.join(safe_name(name));
    if home.exists() {
        bail!("{} exists already", home.display());
    }
    std::fs::create_dir_all(folder)?;
    if crate::drill::free_space(folder).is_some_and(|free| free / 2 < size) {
        bail!("{} has too little space: Hyper-V copies the files once more, so twice {} is needed", folder.display(), humansize::format_size(size, humansize::BINARY));
    }
    let staging = Staging::create(folder)?;
    let handle = tokio::runtime::Handle::current();
    for n in files {
        let rest = &n.path[below.len()..];
        if rest.split('/').any(|p| p.is_empty() || p == "." || p == ".." || p.contains(['\\', ':'])) {
            bail!("the backup has a file with an impossible name: {rest}");
        }
        let to = staging.0.join(rest);
        std::fs::create_dir_all(to.parent().expect("below the folder"))?;
        info!("restoring {rest}");
        let mut from = crate::disk::Cursor::new(handle.block_on(crate::disk::open_file(repo.clone(), n))?);
        std::io::copy(&mut std::io::BufReader::with_capacity(1 << 20, &mut from), &mut std::fs::File::create_new(&to)?).with_context(|| format!("writing {}", to.display()))?;
    }
    let settings = walkdir::WalkDir::new(&staging.0).into_iter().flatten().find(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("vmcx")) && !e.path().components().any(|c| c.as_os_str() == "Snapshots"));
    let settings = settings.context("the backup has no settings of the machine (.vmcx)")?;
    let said = powershell(
        "$r = Compare-VM -Path $env:CBR_FROM -Copy -GenerateNewId -VirtualMachinePath $env:CBR_HOME -SnapshotFilePath $env:CBR_HOME -SmartPagingFilePath $env:CBR_HOME -VhdDestinationPath (Join-Path $env:CBR_HOME 'Virtual Hard Disks'); \
         foreach ($i in $r.Incompatibilities) { if ($i.MessageId -eq 33012) { $i.Source | Disconnect-VMNetworkAdapter; 'a network adapter is not connected: its switch does not exist here' } }; \
         $v = Import-VM -CompatibilityReport $r; Rename-VM -VM $v -NewName $env:CBR_NAME",
        &[("CBR_FROM", settings.path().to_str().context("unusable path")?), ("CBR_HOME", home.to_str().context("unusable path")?), ("CBR_NAME", name)],
    )
    .context("Import-VM")?;
    Ok(said.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guests(names: &[&str]) -> Vec<Guest> {
        names.iter().enumerate().map(|(i, n)| Guest { name: n.to_string(), id: format!("vm-{i}"), running: true, size: 0 }).collect()
    }

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn chooses_machines() {
        let g = guests(&["web01", "Web02", "db", "test [old]", "a/b", "a_b"]);
        let pick = |m: &[&str], x: &[&str]| choose(&g, &strings(m), &strings(x)).unwrap();
        assert_eq!(pick(&["web*", "db"], &["web02"]).0, [(0, "web01".to_string()), (2, "db".into())]);
        assert_eq!(pick(&["test [old]", "gone"], &[]), (vec![(3, "test _old_".to_string())], strings(&["gone"])));
        assert_eq!(pick(&["a/b"], &[]).0, [(4, "a_b (vm-4)".to_string())]);
        assert_eq!(pick(&["*"], &[]).0.len(), 6);
    }

    #[test]
    fn one_failure_does_not_stop_the_others() {
        let g = guests(&["a", "b"]);
        let (mut stored, mut problems) = (Vec::new(), Vec::new());
        let all = strings(&["*"]);
        let mut run = |bad: &[usize]| {
            each("x", &g, (&all, &[]), &mut |p, _| { stored.push(p.to_string()); Ok(1) }, &mut |p| { problems.push(p.incomplete); Ok(()) }, |i, dir, store| {
                if bad.contains(&i) { bail!("broken") }
                store(&format!("{dir}/disk"), &mut &b"x"[..]).map(|_| vec!["note".into()])
            })
        };
        assert!(run(&[0]).is_ok());
        assert!(run(&[0, 1]).is_err());
        assert_eq!(stored, ["x/a/INCOMPLETE.txt", "x/b/disk", "x/a/INCOMPLETE.txt", "x/b/INCOMPLETE.txt"]);
        assert_eq!(problems, [true, false, true, true]);
    }

    #[test]
    fn finds_the_size_of_a_container() {
        let entry = |name: &str, data: &str| {
            let mut h = vec![0; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            let size = format!("{:011o}", data.len());
            h[124..135].copy_from_slice(size.as_bytes());
            h.extend(data.as_bytes());
            h.resize(h.len().next_multiple_of(512), 0);
            h
        };
        let conf = |s: &str| [entry("./", ""), entry("./etc/vzdump/pct.fw", &"x".repeat(700)), entry("./etc/vzdump/pct.conf", s)].concat();
        let size = |s: &str| container_size(&mut &conf(s)[..]);
        assert_eq!(size("arch: amd64\nrootfs: local-lvm:vm-1-disk-0,size=8G\n"), Some(8));
        assert_eq!(size("rootfs: a:b,size=1500M,acl=1\n"), Some(2));
        assert_eq!(size("arch: amd64\n[old]\nrootfs: a:b,size=9G\n"), None);
        assert_eq!(container_size(&mut &b"no archive"[..]), None);
    }

    #[test]
    fn reads_proxmox_lists() {
        let json = r#"[{"vmid":100,"name":"web","node":"pve1","type":"qemu","status":"running","maxdisk":5,"template":0},
            {"vmid":101,"name":"ct","node":"pve1","type":"lxc","status":"stopped"},
            {"vmid":102,"name":"far","node":"pve2","type":"qemu"},{"vmid":9000,"name":"tpl","node":"pve1","type":"qemu","template":1}]"#;
        let l = proxmox_list(json, "pve1").unwrap();
        assert_eq!(l.iter().map(|g| (g.guest.id.as_str(), g.container)).collect::<Vec<_>>(), [("101", true), ("100", false)]);
    }
}

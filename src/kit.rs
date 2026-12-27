//! The recovery kit: a folder with everything needed to restore on a new computer when this
//! one is gone. Settings, the sealed keys, this program, and step-by-step instructions.

use crate::config::{Config, JobConfig, RepoConfig};
use crate::model::Snapshot;
use crate::repo::{hostname, Repo, RepoMeta};
use crate::{open_repo, storage};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Local, Utc};
use humansize::{format_size, BINARY};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longest time to wait for one repository.
const PATIENCE: Duration = Duration::from_secs(90);

/// Remembers the last kit, to tell when it is out of date.
#[derive(Serialize, Deserialize)]
struct Stamp {
    created: DateTime<Utc>,
    config_hash: String,
}

pub struct LastKit {
    pub created: DateTime<Utc>,
    /// The config file has not changed since.
    pub current: bool,
}

fn stamp_path(config: &Config) -> PathBuf {
    config.general.state_dir.join("recovery-kit.json")
}

fn config_hash(text: &[u8]) -> String {
    blake3::hash(text).to_hex().to_string()
}

pub fn last_kit(config: &Config) -> Option<LastKit> {
    let stamp: Stamp = serde_json::from_slice(&std::fs::read(stamp_path(config)).ok()?).ok()?;
    let current = config.file.as_ref().and_then(|f| std::fs::read(f).ok()).is_some_and(|t| config_hash(&t) == stamp.config_hash);
    Some(LastKit { created: stamp.created, current })
}

/// Create a file that only the current user can read.
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path).and_then(|mut f| f.write_all(data).and_then(|()| f.sync_all())).with_context(|| format!("writing {}", path.display()))
}

fn private_folder(path: &Path) -> Result<()> {
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path).with_context(|| format!("creating {} (it must not exist yet)", path.display()))
}

/// Names of the variables used as `${NAME}` anywhere in the config, comments excluded.
fn variables(value: &toml::Value, out: &mut BTreeSet<String>) {
    match value {
        toml::Value::String(s) => {
            let mut rest = s.as_str();
            while let Some((_, after)) = rest.split_once("${") {
                let Some((name, tail)) = after.split_once('}') else { break };
                if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    out.insert(name.into());
                }
                rest = tail;
            }
        }
        toml::Value::Array(a) => a.iter().for_each(|v| variables(v, out)),
        toml::Value::Table(t) => t.values().for_each(|v| variables(v, out)),
        _ => {}
    }
}

/// Files used as `${file:PATH}` anywhere in the config.
fn referenced_files(value: &toml::Value, out: &mut BTreeSet<PathBuf>) {
    match value {
        toml::Value::String(s) => {
            let start = format!("${{{}", crate::config::FILE_REF);
            out.extend(s.split(start.as_str()).skip(1).filter_map(|r| r.split_once('}')).map(|(p, _)| PathBuf::from(p)));
        }
        toml::Value::Array(a) => a.iter().for_each(|v| referenced_files(v, out)),
        toml::Value::Table(t) => t.values().for_each(|v| referenced_files(v, out)),
        _ => {}
    }
}

/// Files outside the config that hold secrets: password files, SSH keys, cloud credentials.
fn secret_files(config: &Config, value: &toml::Value) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    referenced_files(value, &mut out);
    for repo in config.repositories.values() {
        out.extend(repo.password_file.clone());
        if !storage::is_local(&repo.backend) {
            let files = repo.expanded_options().unwrap_or_default().into_values().map(PathBuf::from);
            out.extend(files.filter(|p| p.is_absolute() && p.is_file()));
        }
    }
    out
}

/// What was learned about a repository while making the kit.
struct Seen {
    snapshots: Vec<Snapshot>,
    encrypted: bool,
}

async fn look(config: &Config, name: &str, keys: &Path) -> Result<Seen> {
    let work = async {
        // Opening it also proves that the configured password is the right one.
        let repo = open_repo(config, name, false).await?;
        let file = keys.join(format!("{}.json", crate::scheduler::file_safe(name)));
        write_private(&file, &serde_json::to_vec_pretty(&repo.meta)?)?;
        Ok(Seen { snapshots: repo.list_snapshots().await?, encrypted: repo.keys.is_encrypted() })
    };
    tokio::time::timeout(PATIENCE, work).await.map_err(|_| anyhow!("no answer within {} seconds", PATIENCE.as_secs()))?
}

fn quote(s: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "._-/:=".contains(c) || (cfg!(windows) && c == '\\');
    if !s.is_empty() && s.chars().all(plain) {
        s.into()
    } else if cfg!(windows) {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn where_it_is(repo: &RepoConfig) -> String {
    let mut parts = vec![repo.backend.clone()];
    // Addresses only: other options can be secrets.
    for key in ["endpoint", "bucket", "container", "account_name", "user", "username", "region", "root"] {
        if let Some(v) = repo.options.get(key) {
            parts.push(format!("{key} {v}"));
        }
    }
    parts.join(", ")
}

pub struct Kit {
    pub dir: PathBuf,
    /// Parts that are missing or could not be tested.
    pub warnings: Vec<String>,
    pub has_passwords: bool,
}

/// Make the kit in the new folder `dir`.
pub async fn create(config: &Config, dir: &Path, with_passwords: bool) -> Result<Kit> {
    let file = config.file.as_ref().context("a recovery kit needs a config file (see `cbr validate`)")?;
    let text = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let value: toml::Value = toml::from_str(std::str::from_utf8(&text)?)?;
    let mut warnings = Vec::new();

    private_folder(dir)?;
    write_private(&dir.join("cbr.toml"), &text)?;
    let keys = dir.join("keys");
    private_folder(&keys)?;
    let program = if cfg!(windows) { "cbr.exe" } else { "cbr" };
    let copied = std::env::current_exe().and_then(|exe| std::fs::copy(exe, dir.join(program)));
    if let Err(e) = copied {
        warnings.push(format!("the program itself could not be added: {e}"));
    }

    let mut seen = BTreeMap::new();
    for name in config.repositories.keys() {
        match look(config, name, &keys).await {
            Ok(s) => {
                seen.insert(name.as_str(), s);
            }
            Err(e) => warnings.push(format!("repository '{name}' could not be opened, so its keys are not in the kit: {e:#}")),
        }
    }

    let mut names = BTreeSet::new();
    variables(&value, &mut names);
    names.extend(config.repositories.values().filter_map(|r| r.password_env.clone()));
    let uses_default = |r: &RepoConfig| r.password.is_none() && r.password_env.is_none() && r.password_file.is_none();
    if config.repositories.iter().any(|(n, r)| uses_default(r) && seen.get(n.as_str()).is_none_or(|s| s.encrypted)) {
        names.insert("CBR_PASSWORD".into());
    }
    let files = secret_files(config, &value);
    if with_passwords {
        // The byte order mark makes Windows PowerShell read the file as UTF-8.
        let mut out = String::from(if cfg!(windows) { "\u{feff}" } else { "" });
        for n in &names {
            match std::env::var(n) {
                Ok(v) if v.contains('\n') => warnings.push(format!("{n} has several lines and is not in the kit")),
                Ok(v) if cfg!(windows) => writeln!(out, "$env:{n} = '{}'", v.replace('\'', "''"))?,
                Ok(v) => writeln!(out, "export {n}='{}'", v.replace('\'', "'\\''"))?,
                Err(_) => warnings.push(format!("{n} is not set here, so its value is not in the kit")),
            }
        }
        write_private(&dir.join(passwords_file()), out.as_bytes())?;
        if !files.is_empty() {
            let secrets = dir.join("secret-files");
            private_folder(&secrets)?;
            for f in &files {
                let res = std::fs::read(f).map_err(Into::into).and_then(|data| write_private(&secrets.join(crate::scheduler::file_safe(&f.to_string_lossy())), &data));
                if let Err(e) = res {
                    warnings.push(format!("{} is not in the kit: {e:#}", f.display()));
                }
            }
        }
    }

    let guide = guide(config, file, &seen, &names, &files, with_passwords, &warnings)?;
    // Notepad on older Windows shows bare line feeds as one line.
    let guide = if cfg!(windows) { guide.replace('\n', "\r\n") } else { guide };
    write_private(&dir.join("RECOVERY.txt"), guide.as_bytes())?;

    let stamp = Stamp { created: Utc::now(), config_hash: config_hash(&text) };
    // An incomplete kit does not count.
    if warnings.is_empty() {
        let saved = std::fs::create_dir_all(&config.general.state_dir)
            .and_then(|()| std::fs::write(stamp_path(config), serde_json::to_vec(&stamp)?));
        if let Err(e) = saved {
            warnings.push(format!("could not remember that this kit was made: {e}"));
        }
    }
    Ok(Kit { dir: dir.into(), warnings, has_passwords: with_passwords })
}

fn passwords_file() -> &'static str {
    if cfg!(windows) { "PASSWORDS.ps1" } else { "PASSWORDS.sh" }
}

fn guide(
    config: &Config,
    file: &Path,
    seen: &BTreeMap<&str, Seen>,
    names: &BTreeSet<String>,
    files: &BTreeSet<PathBuf>,
    with_passwords: bool,
    warnings: &[String],
) -> Result<String> {
    let (cbr, shell) = if cfg!(windows) { (".\\cbr.exe -c cbr.toml", "PowerShell as administrator") } else { ("./cbr -c cbr.toml", "a terminal as root") };
    let mut t = String::new();
    writeln!(t, "RECOVERY KIT for {}\nMade {} with cbr {} on {} {}\n{}\n", hostname(), Local::now().format("%Y-%m-%d %H:%M"),
        env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH, "=".repeat(72))?;
    writeln!(t, "\
Use this when the computer is lost, broken or attacked. Work from top to bottom.

BEFORE YOU START
  * Do not write to the old disks if they still work. They may be needed.
  * After an attack, disconnect the network first, and restore to a freshly
    installed computer, from a backup made before the attack.
  * Restoring never changes the backups. You can try as often as you like.
  * Do not start `cbr daemon` until everything is back. It would make new
    backups of the empty computer, and may remove old ones.\n")?;
    if !warnings.is_empty() {
        writeln!(t, "THIS KIT IS NOT COMPLETE")?;
        warnings.iter().try_for_each(|w| writeln!(t, "  * {w}"))?;
        writeln!(t)?;
    }

    writeln!(t, "STEP 1. PREPARE")?;
    writeln!(t, "  Copy this folder to the disk of the new computer. Open {shell}\n  and go to that folder.")?;
    if !cfg!(windows) {
        writeln!(t, "\n      chmod +x cbr")?;
    }
    writeln!(t, "      {} --version\n", cbr.split(' ').next().unwrap_or(cbr))?;
    writeln!(t, "  If the program does not run there, get cbr {} or newer for that system.", env!("CARGO_PKG_VERSION"))?;
    writeln!(t, "  The settings came from {}. They are in cbr.toml here.\n", file.display())?;

    writeln!(t, "STEP 2. PASSWORDS")?;
    if names.is_empty() && files.is_empty() {
        writeln!(t, "  Nothing to do: all that is needed is in cbr.toml.")?;
    }
    if !names.is_empty() {
        if with_passwords {
            writeln!(t, "  They are in this kit. Load them:\n")?;
            if cfg!(windows) {
                writeln!(t, "      Set-ExecutionPolicy -Scope Process Bypass -Force")?;
            }
            writeln!(t, "      {}", if cfg!(windows) { ". .\\PASSWORDS.ps1" } else { ". ./PASSWORDS.sh" })?;
        } else {
            writeln!(t, "  The values are NOT in this kit. Set each of these from your password\n  manager. Without them the backups cannot be opened by anyone.\n")?;
            for n in names {
                writeln!(t, "      {}", if cfg!(windows) { format!("$env:{n} = '...'") } else { format!("export {n}='...'") })?;
            }
        }
    }
    if !files.is_empty() {
        writeln!(t, "\n  These files must exist{}:\n", if with_passwords { ". Copy them from secret-files to" } else { " again, readable only by you" })?;
        for f in files {
            match with_passwords {
                true => writeln!(t, "      {}\n        from secret-files/{}", f.display(), crate::scheduler::file_safe(&f.to_string_lossy()))?,
                false => writeln!(t, "      {}", f.display())?,
            }
        }
        if !cfg!(windows) {
            writeln!(t, "\n  SSH refuses keys that others can read: chmod 600 FILE")?;
        }
    }

    writeln!(t, "\nSTEP 3. REACH THE BACKUPS")?;
    writeln!(t, "  Each command must list backups. One repository that works is enough.\n")?;
    for (name, repo) in &config.repositories {
        writeln!(t, "      {cbr} snapshots -r {}", quote(name))?;
        writeln!(t, "        {}", where_it_is(repo))?;
        if storage::is_local(&repo.backend) {
            writeln!(t, "        Connect that disk or network folder first. If its path is different\n        now, change `root` in cbr.toml.")?;
        }
    }
    writeln!(t, "\n  If it says \"no repository found here\" although the data is there, its key\n  file is lost. Put it back from this kit:\n")?;
    writeln!(t, "      {cbr} restore-key -r NAME {}\n", if cfg!(windows) { "keys\\NAME.json" } else { "keys/NAME.json" })?;

    writeln!(t, "STEP 4. RESTORE")?;
    writeln!(t, "  `latest` is the newest backup. After an attack or a mistake, use the id of\n  an older one from the list instead. Most urgent first: you decide the order.")?;
    for (name, job) in &config.jobs {
        guide_job(&mut t, cbr, name, job, seen)?;
    }
    if let Some(b) = &config.backint {
        writeln!(t, "\n--- SAP HANA through Backint")?;
        writeln!(t, "  Set up cbr for HANA again with repository {}, then recover in SAP HANA cockpit.", b.repository)?;
    }

    writeln!(t, "\nSTEP 5. BACK TO NORMAL")?;
    writeln!(t, "  1. Check the restored data with the people who use it.")?;
    writeln!(t, "  2. Install cbr, copy cbr.toml to {},\n     and set the passwords for the service.", file.display())?;
    writeln!(t, "  3. After an attack, change all passwords and cloud keys. If the attacker may\n     have had a backup password, start a new repository with a new password:\n     changing the password of the old one does not lock out a copied key.")?;
    writeln!(t, "  4. Start the service. Run `cbr ready`, and make a new recovery kit.")?;
    writeln!(t, "\nNOTES (people to call, licence numbers, where the disks are)\n")?;
    for _ in 0..5 {
        writeln!(t, "  {}\n", "_".repeat(68))?;
    }
    Ok(t)
}

fn guide_job(t: &mut String, cbr: &str, name: &str, job: &JobConfig, seen: &BTreeMap<&str, Seen>) -> Result<()> {
    writeln!(t, "\n--- {name}")?;
    let sources: Vec<String> = job.sources.iter().map(|p| p.display().to_string()).collect();
    let all = sources.iter().cloned().chain(job.extras().into_iter().map(|e| e.label()));
    writeln!(t, "  Holds: {}", all.collect::<Vec<_>>().join(", "))?;
    let host = hostname();
    let mut shared = false;
    for repo in std::iter::once(&job.repository).chain(&job.copy_to) {
        shared |= seen.get(repo.as_str()).is_some_and(|s| s.snapshots.iter().any(|s| s.job == name && s.hostname != host));
        let newest = seen.get(repo.as_str()).and_then(|s| s.snapshots.iter().filter(|s| s.job == name && s.hostname == host).max_by_key(|s| s.time));
        match newest {
            Some(s) => writeln!(t, "  In {repo}: newest backup {} ({} files, {})", s.time.with_timezone(&Local).format("%Y-%m-%d %H:%M"), s.stats.files, format_size(s.stats.total_bytes, BINARY))?,
            None => writeln!(t, "  In {repo}: no backup seen when this kit was made")?,
        }
    }
    if shared {
        writeln!(t, "  Other computers store a job of this name too; --host picks the right one.")?;
    }
    let r = quote(&job.repository);
    let j = if shared { format!("{} --host {}", quote(name), quote(&host)) } else { quote(name) };
    let folder = if cfg!(windows) { format!("C:\\restored\\{}", crate::scheduler::file_safe(name)) } else { format!("/restored/{}", crate::scheduler::file_safe(name)) };
    let instead = if job.copy_to.is_empty() { String::new() } else { format!(" (or -r {})", job.copy_to.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", -r ")) };
    writeln!(t, "\n  Into a separate folder, to look first{instead}:\n")?;
    writeln!(t, "      {cbr} restore -r {r} latest --job {j} --target {folder}")?;
    if !job.sources.is_empty() {
        writeln!(t, "\n  Or straight to where it was. This replaces files that differ:\n")?;
        let mut include = String::new();
        if !job.extras().is_empty() {
            for s in &job.sources {
                write!(include, " -i {}", quote(&globset::escape(&crate::backup::repo_path(s).0)))?;
            }
        }
        writeln!(t, "      {cbr} restore -r {r} latest --job {j}{include} --target /")?;
        if job.sources.iter().any(|s| s.parent().is_none()) {
            writeln!(t, "\n  This backup holds a whole system. Do that only from a rescue system, with the\n  new disk mounted and its folder as the target, never over a running system.")?;
        }
    }
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let at = |path: String| format!("{folder}{sep}{}", if cfg!(windows) { path.replace('/', "\\") } else { path });
    for db in &job.databases {
        writeln!(t, "\n  {}: restore to the folder above, then:\n", db.label())?;
        for line in db.restore_steps(&at(db.repo_path())) {
            writeln!(t, "      {line}")?;
        }
    }
    for d in &job.disks {
        writeln!(t, "\n  {}: from a rescue system. THIS ERASES THE TARGET DISK. Check its name with lsblk.\n", d.label())?;
        writeln!(t, "      {cbr} cat -r {r} latest {} --job {j} > /dev/NEW_DISK", quote(&d.repo_path()))?;
    }
    for m in &job.machines {
        writeln!(t, "\n  {}: restore to the folder above. In {}:\n", m.label(), at(m.repo_path()))?;
        writeln!(t, "      Look up the disk paths and formats in machine.xml. For each disk:")?;
        writeln!(t, "      qemu-img convert -O FORMAT DISK.img PATH_FROM_MACHINE_XML")?;
        writeln!(t, "      virsh define machine.xml")?;
    }
    for v in &job.vsphere {
        writeln!(t, "\n  {}: list the machines in the backup, then create one again. The new machine", v.label())?;
        writeln!(t, "  is switched off; existing machines are not changed:\n")?;
        writeln!(t, "      {cbr} restore-vm -r {r} latest --job {j}")?;
        writeln!(t, "      {cbr} restore-vm -r {r} latest --job {j} NAME --name NEW_NAME")?;
        writeln!(t, "\n  If that server is gone, add --server NEW_SERVER --user USER. Without cbr: restore")?;
        writeln!(t, "  {} and use \"Deploy OVF Template\" in the vSphere client.", at(format!("{}/NAME", v.repo_path())))?;
    }
    for v in &job.hyperv {
        writeln!(t, "\n  {}: on a Hyper-V host, as administrator. D:\\VMs is a folder with enough space:\n", v.label())?;
        writeln!(t, "      {cbr} restore-vm -r {r} latest --job {j}")?;
        writeln!(t, "      {cbr} restore-vm -r {r} latest --job {j} NAME --name NEW_NAME --folder D:\\VMs")?;
        writeln!(t, "\n  Without cbr: restore to the folder above. In PowerShell:\n")?;
        writeln!(t, "      $f = Get-ChildItem '{}' -Recurse -Filter *.vmcx", at(format!("{}/NAME/Virtual Machines", v.repo_path())))?;
        writeln!(t, "      Import-VM -Path $f.FullName -Copy -GenerateNewId -VhdDestinationPath D:\\VMs\\NAME -VirtualMachinePath D:\\VMs\\NAME")?;
    }
    for v in &job.proxmox {
        writeln!(t, "\n  {}: on a Proxmox node, as root:\n", v.label())?;
        writeln!(t, "      {cbr} restore-vm -r {r} latest --job {j}")?;
        writeln!(t, "      {cbr} restore-vm -r {r} latest --job {j} NAME --storage local-lvm")?;
        writeln!(t, "\n  Or by hand, with a free number as NEW_ID:\n")?;
        writeln!(t, "      {cbr} ls -r {r} latest {}", v.repo_path())?;
        writeln!(t, "      {cbr} cat -r {r} latest {}/NAME/vzdump-qemu-ID.vma --job {j} | qmrestore - NEW_ID --unique", v.repo_path())?;
        writeln!(t, "      {cbr} cat -r {r} latest {}/NAME/vzdump-lxc-ID.tar --job {j} | pct restore NEW_ID - --unique 1 --rootfs local-lvm:8", v.repo_path())?;
    }
    if !(job.vsphere.is_empty() && job.hyperv.is_empty() && job.proxmox.is_empty() && job.machines.is_empty() && job.disks.is_empty()) {
        writeln!(t, "\n  Only some files of a machine or disk image, or no hypervisor left? Without restoring it:\n")?;
        writeln!(t, "      {cbr} vm-files -r {r} latest --job {j}")?;
        writeln!(t, "      {cbr} vm-files -r {r} latest NAME VOLUME/PATH --target {folder} --job {j}")?;
        writeln!(t, "      {cbr} start-vm -r {r} latest NAME --job {j}")?;
        writeln!(t, "\n  start-vm runs the machine from the backup with QEMU. What it writes is lost when it stops,")?;
        writeln!(t, "  unless you add --keep FOLDER. --merge then makes complete disks of both.")?;
    }
    if let Some(cmd) = &job.pre_command {
        writeln!(t, "\n  Before each backup this command ran, which may explain what is in it:\n\n      {cmd}")?;
    }
    Ok(())
}

/// Put a lost or damaged key file of a repository back, after proving that it fits.
pub async fn restore_key(config: &Config, name: &str, key_file: &Path, password: Option<&str>) -> Result<usize> {
    let raw = std::fs::read(key_file).with_context(|| format!("reading {}", key_file.display()))?;
    let meta: RepoMeta = serde_json::from_slice(&raw).with_context(|| format!("{} is not a key file", key_file.display()))?;
    let op = storage::build_operator(&config.repository(name)?)?;
    if Repo::read_meta(&op).await.is_ok() {
        bail!("repository '{name}' still has a working key file; nothing was changed");
    }
    let repo = Repo::open_with(name, op, meta, password, config.general.concurrency)?;
    let (good, broken) = repo.load_snapshots().await?;
    if good.is_empty() {
        bail!(
            "these keys do not open any backup in '{name}' ({} found); nothing was changed. \
             Is it the right repository and the right file?",
            broken.len()
        );
    }
    repo.save_meta().await.context("writing the key file")?;
    Ok(good.len())
}

/// Default folder of a new kit.
pub fn default_dir() -> PathBuf {
    let host: String = hostname().chars().map(|c| if c.is_alphanumeric() || "-_".contains(c) { c } else { '-' }).collect();
    PathBuf::from(format!("cbr-recovery-{host}-{}", Local::now().format("%Y-%m-%d")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_variables() {
        let v: toml::Value = toml::from_str("a = '${ONE}/${TWO}'\n# ${NOT}\n[b]\nc = ['x${THREE}', '${bad name}', '${']").unwrap();
        let mut out = BTreeSet::new();
        variables(&v, &mut out);
        assert_eq!(out.into_iter().collect::<Vec<_>>(), ["ONE", "THREE", "TWO"]);
        let v: toml::Value = toml::from_str("[a]\nb = '${file:/x/y z}'\nc = ['${ONE}']").unwrap();
        let mut out = BTreeSet::new();
        referenced_files(&v, &mut out);
        assert_eq!(out.into_iter().collect::<Vec<_>>(), [PathBuf::from("/x/y z")]);
    }
}

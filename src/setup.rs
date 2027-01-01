//! Changing the settings from the dashboard or `cbr setup`: edits the config file, keeping its
//! comments, and puts secrets in private files next to it.

use crate::config::{Config, JobConfig, MailSecurity, RepoConfig, Retention, WebhookOn};
use crate::repo::Repo;
use crate::scheduler::{file_safe, JobRunner};
use crate::{providers, storage};
use anyhow::{anyhow, bail, Context, Result};
use opendal::Operator;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use toml_edit::{value, Array, ArrayOfTables, DocumentMut, Item, Table};

/// Longest time to wait for a storage place while it is added.
const PATIENCE: Duration = Duration::from_secs(45);

/// One change at a time.
static EDITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---- files ---------------------------------------------------------------

pub(crate) fn private_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let written = o.open(path).and_then(|mut f| f.write_all(data).and_then(|()| f.sync_all()));
    written.with_context(|| format!("writing {}", path.display()))
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S%.6f").to_string()
}

/// Save a secret next to the config file. An earlier one with this name is kept under another
/// name: losing a repository password would mean losing the backups.
fn save_secret(config_file: &Path, name: &str, secret: &str) -> Result<PathBuf> {
    let dir = config_file.parent().unwrap_or(Path::new(".")).join("secrets");
    if !dir.is_dir() {
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let path = std::path::absolute(dir.join(file_safe(name)))?;
    if path.exists() {
        if std::fs::read_to_string(&path).is_ok_and(|old| old.trim_end() == secret) {
            return Ok(path);
        }
        std::fs::rename(&path, path.with_extension(format!("old-{}", now_stamp())))?;
    }
    private_file(&path, format!("{secret}\n").as_bytes())?;
    Ok(path)
}

fn reference(path: &Path) -> Result<String> {
    let p = path.to_str().context("the path of the config file has unusual characters")?;
    if p.contains('}') {
        bail!("the path of the config file must not contain a brace");
    }
    Ok(format!("${{{}{p}}}", crate::config::FILE_REF))
}

/// Change the config file. Nothing is written if the result would not work.
fn edit(file: &Path, change: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<Config> {
    // Replace the real file, not a link to it.
    let real = file.canonicalize().with_context(|| format!("finding {}", file.display()))?;
    let text = std::fs::read_to_string(&real).with_context(|| format!("reading {}", real.display()))?;
    let mut doc: DocumentMut = text.parse().context("parsing the config file")?;
    change(&mut doc)?;
    let new = doc.to_string();
    let mut config: Config = toml::from_str(&new).context("the new settings are not valid")?;
    config.validate()?;
    config.file = Some(file.to_path_buf());
    if new != text {
        // cbr on the command line and the service may both be at it.
        if std::fs::read_to_string(&real).ok().as_deref() != Some(text.as_str()) {
            bail!("{} was changed by someone else at the same moment; try again", real.display());
        }
        let tmp = real.with_extension(format!("tmp-{}", now_stamp()));
        private_file(&tmp, new.as_bytes())?;
        let swap = std::fs::metadata(&real)
            .and_then(|m| std::fs::set_permissions(&tmp, m.permissions()))
            .and_then(|()| std::fs::copy(&real, real.with_extension("toml.bak")))
            .and_then(|_| std::fs::rename(&tmp, &real));
        if let Err(e) = swap {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("replacing {}", real.display()));
        }
    }
    Ok(config)
}

fn config_file(config: &Config) -> Result<PathBuf> {
    config.file.clone().context("cbr runs without a config file; run `cbr setup` first")
}

/// Change the config file and use the new settings right away.
fn apply(runner: &JobRunner, change: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    let config = edit(&config_file(&runner.config())?, change)?;
    runner.set_config(config);
    Ok(())
}

/// The table `[parent.name]`, created if needed.
fn table<'a>(doc: &'a mut DocumentMut, path: &[&str]) -> Result<&'a mut Table> {
    let mut t = doc.as_table_mut();
    for (i, key) in path.iter().enumerate() {
        let item = t.entry(key).or_insert_with(|| {
            let mut new = Table::new();
            new.set_implicit(i + 1 < path.len());
            Item::Table(new)
        });
        if let Some(inline) = item.as_inline_table().cloned() {
            *item = Item::Table(inline.into_table());
        }
        t = item.as_table_mut().with_context(|| format!("[{}] is not a table", path[..=i].join(".")))?;
    }
    Ok(t)
}

fn set(t: &mut Table, key: &str, v: Option<impl Into<toml_edit::Value>>) {
    match v {
        // Replacing only the value keeps comments behind it.
        Some(v) => {
            let mut v: toml_edit::Value = v.into();
            if let Some(old) = t.get(key).and_then(Item::as_value) {
                *v.decor_mut() = old.decor().clone();
            }
            t[key] = value(v);
        }
        None => {
            t.remove(key);
        }
    }
}

fn texts(list: &[String]) -> Option<Array> {
    let list: Array = list.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    (!list.is_empty()).then_some(list)
}

fn filled(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn check_name(name: &str) -> Result<()> {
    let ok = |c: char| c.is_alphanumeric() || "-_. ".contains(c);
    if name.is_empty() || name.len() > 60 || name != name.trim() || !name.chars().all(ok) {
        bail!("choose a name of letters, digits, spaces, dashes and dots, at most 60 long");
    }
    Ok(())
}

// ---- first start ---------------------------------------------------------

/// Make the dashboard ready for managing cbr. Returns its address and the access token.
pub fn prepare(file: &Path) -> Result<(String, String)> {
    if !file.exists() {
        if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        private_file(file, b"# Settings of cbr. All options: examples/cbr.toml and README.md.\n")?;
    }
    let config = Config::load(file)?;
    let token = match &config.web.token {
        Some(t) => crate::config::expand_env(t)?.trim().to_string(),
        None => hex::encode(rand::random::<[u8; 24]>()),
    };
    let secret = match config.web.token {
        Some(_) => None,
        None => Some(reference(&save_secret(file, "web.token", &token)?)?),
    };
    let config = edit(file, |doc| {
        let web = table(doc, &["web"])?;
        if !web.contains_key("listen") {
            set(web, "listen", Some("127.0.0.1:8484"));
        }
        if secret.is_some() {
            set(web, "token", secret);
        }
        set(web, "manage", Some(true));
        Ok(())
    })?;
    Ok((config.web.listen.unwrap_or_default(), token))
}

/// Switch HTTPS for other computers on or off. The daemon uses it after a restart.
pub fn set_https(file: &Path, listen: Option<&str>) -> Result<Config> {
    if let Some(a) = listen {
        a.parse::<std::net::SocketAddr>().with_context(|| format!("'{a}' is not an address such as {}", crate::https::USUAL))?;
    }
    edit(file, |doc| {
        set(table(doc, &["web"])?, "https_listen", listen);
        Ok(())
    })
}

// ---- storage -------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageForm {
    #[serde(default)]
    name: String,
    provider: String,
    #[serde(default)]
    values: BTreeMap<String, String>,
    /// The bucket has object lock.
    #[serde(default)]
    locked: bool,
    /// Password of the backups. Empty = make one.
    password: Option<String>,
}

impl StorageForm {
    pub fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Serialize)]
pub struct Tested {
    /// The place already holds a cbr repository.
    pub existing: bool,
}

#[derive(Serialize)]
pub struct Added {
    pub existing: bool,
    /// Shown once, so that it can be written down.
    pub new_password: Option<String>,
    pub snapshots: usize,
}

fn repo_config(form: &StorageForm) -> Result<RepoConfig> {
    let (backend, options) = providers::options(&form.provider, &form.values, form.locked)?;
    if backend == "fs" && options.get("root").is_some_and(|r| !Path::new(r).is_absolute()) {
        bail!("give the full path of the folder");
    }
    Ok(RepoConfig { backend: backend.into(), options, immutable: form.locked, ..Default::default() })
}

/// Write, read and delete a small file.
async fn probe(op: &Operator) -> Result<Tested> {
    let work = async {
        let existing = op.exists("config").await.context("cannot reach it")?;
        let path = format!("locks/test-{}", hex::encode(rand::random::<[u8; 8]>()));
        let data = b"cbr was here".to_vec();
        storage::put(op, &path, data.clone()).await.context("connected, but writing is not possible")?;
        let back = op.read(&path).await.context("writing works, but reading does not");
        let deleted = op.delete(&path).await.context("writing works, but deleting does not. Without it, old backups can never be removed");
        if back?.to_vec() != data {
            bail!("what was read back is not what was written");
        }
        deleted?;
        Ok(Tested { existing })
    };
    tokio::time::timeout(PATIENCE, work)
        .await
        .map_err(|_| anyhow!("no answer within {} seconds. Check the address, region and network", PATIENCE.as_secs()))?
}

pub async fn test_storage(form: &StorageForm) -> Result<Tested> {
    probe(&storage::build_impatient(&repo_config(form)?)?).await
}

fn new_password() -> String {
    // No characters that look alike: people copy this from paper. 25 of 31 is 123 bits.
    const LETTERS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut rng = rand::rngs::OsRng;
    let groups: Vec<String> = (0..5).map(|_| (0..5).map(|_| LETTERS[rng.gen_range(0..LETTERS.len())] as char).collect()).collect();
    groups.join("-")
}

pub async fn add_storage(runner: &JobRunner, form: StorageForm) -> Result<Added> {
    check_name(&form.name)?;
    let _one = EDITING.lock().await;
    let config = runner.config();
    let file = config_file(&config)?;
    if config.repositories.contains_key(&form.name) {
        bail!("there is already a storage called '{}'", form.name);
    }
    let rc = repo_config(&form)?;
    let op = storage::build_impatient(&rc)?;
    let tested = probe(&op).await?;
    let given = form.password.as_deref().filter(|p| !p.is_empty());
    if given.is_some_and(|p| p.contains(['\n', '\r'])) {
        bail!("the password must be one line");
    }
    let mut created = None;
    let (password, snapshots) = if tested.existing {
        let encrypted = Repo::read_meta(&op).await?.encryption.is_some();
        if encrypted && given.is_none() {
            bail!("this place already holds cbr backups. Enter their password to use them");
        }
        let repo = Repo::open(&form.name, op, given.filter(|_| encrypted), config.general.concurrency).await?;
        (given.filter(|_| encrypted).map(String::from), repo.snapshot_ids().await?.len())
    } else {
        let password = match given {
            Some(p) if p.chars().count() < 12 => bail!("use a password of at least 12 characters, or leave it empty to get a strong one"),
            Some(p) => p.to_string(),
            None => created.insert(new_password()).clone(),
        };
        (Some(password), 0)
    };
    // Save the password before the repository exists: it can never be opened without.
    let password_file = match &password {
        Some(p) => Some(save_secret(&file, &format!("{}.password", form.name), p)?),
        None => None,
    };
    if !tested.existing {
        Repo::init(&form.name, storage::build_operator(&rc)?, password.as_deref(), config.general.concurrency).await?;
    }
    let provider = providers::all().into_iter().find(|p| p.id == form.provider).context("unknown kind of storage")?;
    let mut options = Table::new();
    for (key, v) in &rc.options {
        let secret = provider.fields.iter().any(|f| f.secret && f.key == key);
        let v = if secret { reference(&save_secret(&file, &format!("{}.{key}", form.name), v)?)? } else { v.clone() };
        options[key] = value(v);
    }
    apply(runner, |doc| {
        let t = table(doc, &["repositories", &form.name])?;
        set(t, "backend", Some(rc.backend.as_str()));
        set(t, "password_file", password_file.as_ref().map(|p| p.to_string_lossy().into_owned()));
        set(t, "check_schedule", Some("0 12 * * SUN"));
        if form.locked {
            set(t, "immutable", Some(true));
        }
        t["options"] = Item::Table(options);
        Ok(())
    })?;
    Ok(Added { existing: tested.existing, new_password: created, snapshots })
}

/// Forget a storage place. Its backups and its password file stay.
pub async fn remove_storage(runner: &JobRunner, name: &str) -> Result<()> {
    let _one = EDITING.lock().await;
    let config = runner.config();
    let used: Vec<&str> = config.jobs.iter().filter(|(_, j)| j.repository == name || j.copy_to.iter().any(|c| c == name)).map(|(n, _)| n.as_str()).collect();
    if !used.is_empty() {
        bail!("{name} is used by: {}. Change or delete these jobs first", used.join(", "));
    }
    apply(runner, |doc| {
        table(doc, &["repositories"])?.remove(name).with_context(|| format!("unknown storage '{name}'"))?;
        Ok(())
    })
}

// ---- jobs ----------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobForm {
    repository: String,
    #[serde(default)]
    copy_to: Vec<String>,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    databases: Vec<DatabaseForm>,
    #[serde(default)]
    guests: Vec<GuestForm>,
    #[serde(default)]
    exclude: Vec<String>,
    schedule: Option<String>,
    drill_schedule: Option<String>,
    /// Unset: leave it as it is, because it is more than this form can show.
    boot_test: Option<BootForm>,
    retention: Retention,
    #[serde(default)]
    catch_up: bool,
    /// Unset: leave it as it is.
    retries: Option<u32>,
    /// The same.
    max_age_hours: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootForm {
    on: bool,
    port: Option<u16>,
}

/// Custom commands are left out on purpose: those are only set in the config file.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct DatabaseForm {
    /// Keep this entry of the config as it is.
    keep: Option<usize>,
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    database: Option<String>,
    host: Option<String>,
    port: Option<i64>,
    user: Option<String>,
    password: Option<String>,
    path: Option<String>,
    user_key: Option<String>,
    staging_dir: Option<String>,
}

const DATABASES: [&str; 8] = ["postgresql", "mysql", "mariadb", "mongodb", "redis", "sqlite", "mssql", "hana"];

impl DatabaseForm {
    fn table(&self, file: &Path, job: &str) -> Result<Table> {
        if !DATABASES.contains(&self.kind.as_str()) {
            bail!("unknown kind of database '{}'", self.kind);
        }
        let mut t = Table::new();
        set(&mut t, "type", Some(self.kind.as_str()));
        let plain = [
            ("name", &self.name), ("database", &self.database), ("host", &self.host), ("user", &self.user),
            ("path", &self.path), ("user_key", &self.user_key), ("staging_dir", &self.staging_dir),
        ];
        for (key, v) in plain {
            if let Some(v) = filled(v) {
                if v.starts_with('-') || v.contains("${") {
                    bail!("'{v}' is not possible as {key}");
                }
                set(&mut t, key, Some(v));
            }
        }
        set(&mut t, "port", self.port);
        if let Some(p) = self.password.as_deref().filter(|p| !p.is_empty()) {
            let label = filled(&self.name).or(filled(&self.database)).unwrap_or("all");
            let path = save_secret(file, &format!("{job}.{}.{label}.db-password", self.kind), p)?;
            set(&mut t, "password", Some(reference(&path)?));
        }
        Ok(t)
    }
}

/// Virtual machines of one hypervisor.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct GuestForm {
    /// Keep this entry of the config as it is.
    keep: Option<usize>,
    /// "vsphere", "hyperv" or "proxmox"
    #[serde(rename = "type")]
    kind: String,
    server: Option<String>,
    user: Option<String>,
    password: Option<String>,
    insecure: bool,
    staging_dir: Option<String>,
    /// Empty: all.
    machines: Vec<String>,
}

const HYPERVISORS: [&str; 3] = ["vsphere", "hyperv", "proxmox"];

impl GuestForm {
    fn text<'a>(&self, v: &'a Option<String>, what: &str) -> Result<&'a str> {
        let v = filled(v).with_context(|| format!("enter the {what}"))?;
        if v.contains("${") {
            bail!("'{v}' is not possible as {what}");
        }
        Ok(v)
    }

    fn table(&self, file: &Path, job: &str) -> Result<Table> {
        let mut t = Table::new();
        match self.kind.as_str() {
            "vsphere" => {
                let server = self.text(&self.server, "server")?;
                set(&mut t, "server", Some(server));
                set(&mut t, "user", Some(self.text(&self.user, "user")?));
                let password = self.password.as_deref().filter(|p| !p.is_empty()).context("enter the password of the server")?;
                set(&mut t, "password", Some(reference(&save_secret(file, &format!("{job}.{server}.vsphere-password"), password)?)?));
                set(&mut t, "insecure", self.insecure.then_some(true));
            }
            "hyperv" => set(&mut t, "staging_dir", Some(self.text(&self.staging_dir, "folder for exports")?)),
            "proxmox" => {}
            other => bail!("unknown kind of virtual machines '{other}'"),
        }
        set(&mut t, "machines", texts(&self.machines));
        Ok(t)
    }
}

/// The machines to choose from.
pub async fn guests(form: GuestForm) -> Result<Value> {
    let list = match form.kind.as_str() {
        "vsphere" => {
            let login = crate::vsphere::Login {
                server: form.text(&form.server, "server")?.into(),
                user: form.text(&form.user, "user")?.into(),
                password: form.password.clone().filter(|p| !p.is_empty()).context("enter the password of the server")?,
                ca_file: None,
                insecure: form.insecure,
                ..Default::default()
            };
            crate::hypervisor::vsphere_guests(&login.literal()).await?
        }
        "hyperv" => tokio::task::spawn_blocking(crate::hypervisor::hyperv_guests).await??,
        "proxmox" => tokio::task::spawn_blocking(crate::hypervisor::proxmox_guests).await??,
        other => bail!("unknown kind of virtual machines '{other}'"),
    };
    Ok(list.iter().map(|g| json!({ "name": g.name, "running": g.running, "size": g.size })).collect())
}

/// What the form needs to change a job. Without secrets.
pub fn job_values(job: &JobConfig) -> Value {
    let databases: Vec<Value> = job.databases.iter().enumerate().map(|(i, d)| json!({ "keep": i, "label": d.label() })).collect();
    let named = |kind: &str, labels: Vec<String>| -> Vec<Value> { labels.into_iter().enumerate().map(|(i, l)| json!({ "type": kind, "keep": i, "label": l })).collect() };
    let guests = [
        named("vsphere", job.vsphere.iter().map(|v| v.label()).collect()),
        named("hyperv", job.hyperv.iter().map(|v| v.label()).collect()),
        named("proxmox", job.proxmox.iter().map(|v| v.label()).collect()),
    ]
    .concat();
    json!({
        "repository": job.repository, "copy_to": job.copy_to,
        "sources": job.sources, "databases": databases, "guests": guests, "exclude": job.exclude,
        "schedule": job.schedule, "drill_schedule": job.drill_schedule,
        "boot_test": match job.boot_test.as_slice() {
            [] => json!({ "on": false }),
            [t] if t.machines.is_empty() => json!({ "on": true, "port": t.port }),
            _ => Value::Null,
        },
        "retention": job.retention.clone().unwrap_or_default(), "catch_up": job.catch_up, "retries": job.retries, "max_age_hours": job.max_age_hours.unwrap_or(0),
        "others": job.disks.len() + job.machines.len(),
    })
}

/// Remove a list of tables, in either way of writing it.
fn take_tables(t: &mut Table, key: &str) -> Vec<Table> {
    match t.remove(key) {
        Some(Item::ArrayOfTables(a)) => a.into_iter().collect(),
        Some(Item::Value(toml_edit::Value::Array(a))) => a.iter().filter_map(|v| v.as_inline_table().cloned().map(|i| i.into_table())).collect(),
        _ => Vec::new(),
    }
}

pub async fn save_job(runner: &JobRunner, name: &str, form: JobForm, new: bool) -> Result<()> {
    let _one = EDITING.lock().await;
    let config = runner.config();
    let file = config_file(&config)?;
    match (config.jobs.get(name), new) {
        (Some(_), true) => bail!("there is already a job called '{name}'"),
        (None, false) => bail!("unknown job '{name}'"),
        (None, true) => check_name(name)?,
        (Some(_), false) => {}
    }
    if let Some(s) = form.sources.iter().map(|s| s.trim()).find(|s| !s.is_empty() && !Path::new(s).is_absolute()) {
        bail!("give the full path of '{s}'");
    }
    apply(runner, |doc| {
        let t = table(doc, &["jobs", name])?;
        set(t, "repository", Some(form.repository.as_str()));
        set(t, "copy_to", texts(&form.copy_to));
        set(t, "sources", texts(&form.sources));
        set(t, "exclude", texts(&form.exclude));
        set(t, "schedule", filled(&form.schedule));
        set(t, "drill_schedule", filled(&form.drill_schedule));
        if let Some(b) = &form.boot_test {
            let old = take_tables(t, "boot_test");
            if b.on {
                // Memory and the like, if someone wrote it into the file, stay.
                let mut one = old.into_iter().next().unwrap_or_default();
                set(&mut one, "port", b.port.map(i64::from));
                let mut list = ArrayOfTables::new();
                list.push(one);
                t.insert("boot_test", Item::ArrayOfTables(list));
            }
        }
        set(t, "catch_up", form.catch_up.then_some(true));
        if let Some(n) = form.retries {
            set(t, "retries", (n > 0).then_some(i64::from(n)));
        }
        if let Some(n) = form.max_age_hours {
            set(t, "max_age_hours", (n > 0).then_some(i64::from(n)));
        }
        let old = take_tables(t, "databases");
        let mut databases = ArrayOfTables::new();
        for d in &form.databases {
            databases.push(match d.keep {
                Some(i) => old.get(i).cloned().context("the databases of this job have changed; open the form again")?,
                None => d.table(&file, name)?,
            });
        }
        if !databases.is_empty() {
            t.insert("databases", Item::ArrayOfTables(databases));
        }
        if let Some(g) = form.guests.iter().find(|g| !HYPERVISORS.contains(&g.kind.as_str())) {
            bail!("unknown kind of virtual machines '{}'", g.kind);
        }
        for kind in HYPERVISORS {
            let old = take_tables(t, kind);
            let mut new = ArrayOfTables::new();
            for g in form.guests.iter().filter(|g| g.kind == kind) {
                new.push(match g.keep {
                    Some(i) => old.get(i).cloned().context("the virtual machines of this job have changed; open the form again")?,
                    None => g.table(&file, name)?,
                });
            }
            if !new.is_empty() {
                t.insert(kind, Item::ArrayOfTables(new));
            }
        }
        let r = &form.retention;
        if r.is_empty() {
            t.remove("retention");
            t.remove("prune");
        } else {
            set(t, "prune", Some(true));
            let t = table(doc, &["jobs", name, "retention"])?;
            let rules = [
                ("keep_last", r.keep_last), ("keep_hourly", r.keep_hourly), ("keep_daily", r.keep_daily),
                ("keep_weekly", r.keep_weekly), ("keep_monthly", r.keep_monthly), ("keep_yearly", r.keep_yearly),
            ];
            for (key, n) in rules {
                set(t, key, n.filter(|n| *n > 0).map(|n| n as i64));
            }
        }
        Ok(())
    })
}

/// Add the job of `cbr dotfiles`, or make it new.
pub fn set_dotfiles(file: &Path, home: &Path, user: Option<&str>, repository: &str, schedule: &str) -> Result<Config> {
    use crate::dotfiles;
    edit(file, |doc| {
        let t = table(doc, &["jobs", dotfiles::JOB])?;
        set(t, "repository", Some(repository));
        set(t, "sources", texts(&[home.display().to_string()]));
        set(t, "exclude", texts(&dotfiles::exclude(home)));
        set(t, "schedule", Some(schedule));
        // Laptops are often off when a backup is due.
        set(t, "catch_up", Some(true));
        let mut programs = Table::new();
        set(&mut programs, "type", Some("command"));
        set(&mut programs, "name", Some("programs.txt"));
        set(&mut programs, "command", Some(dotfiles::list_programs(user)));
        let mut list = ArrayOfTables::new();
        list.push(programs);
        t.insert("databases", Item::ArrayOfTables(list));
        if !t.contains_key("retention") {
            set(t, "prune", Some(true));
            let keep = table(doc, &["jobs", dotfiles::JOB, "retention"])?;
            for (rule, n) in [("keep_daily", 14), ("keep_weekly", 8), ("keep_monthly", 24)] {
                set(keep, rule, Some(n));
            }
        }
        Ok(())
    })
}

/// What the description of a server is called in its backup. Only `cbr server` makes it.
const PLAN: &str = "system.txt";

/// Add the job of `cbr server`, or bring it up to date. What someone has changed stays.
pub fn set_server(file: &Path, stores: &[String], repository: &str, schedule: Option<&str>) -> Result<Config> {
    use crate::{dotfiles, server};
    edit(file, |doc| {
        let there = doc.get("jobs").and_then(|j| j.get(server::JOB)).is_some();
        let local = doc.get("jobs").and_then(|j| j.get(server::JOB)?.get("local_only")?.as_bool()) == Some(true);
        let t = table(doc, &["jobs", server::JOB])?;
        let plan = |d: &Table| d.get("name").and_then(Item::as_str) == Some(PLAN);
        if there && !(local && t.get("databases").and_then(Item::as_array_of_tables).is_some_and(|d| d.iter().any(plan))) {
            bail!("there is a job called '{}' already that `cbr server` has not made. Give it another name in the config file first", server::JOB);
        }
        set(t, "repository", Some(repository));
        if !t.contains_key("sources") {
            set(t, "sources", texts(&["/".to_string()]));
        }
        set(t, "local_only", Some(true));
        // It would leave out /var and /home where these are volumes.
        set(t, "one_file_system", None::<bool>);
        // What someone has added stays, here and in the databases.
        let mut exclude = server::exclude(stores);
        let old = t.get("exclude").and_then(Item::as_array).into_iter().flatten().filter_map(|v| v.as_str());
        for pattern in old {
            if !exclude.iter().any(|e| e == pattern) {
                exclude.push(pattern.into());
            }
        }
        set(t, "exclude", texts(&exclude));
        if schedule.is_some() || !t.contains_key("schedule") {
            set(t, "schedule", Some(schedule.unwrap_or(server::SCHEDULE)));
        }
        if !t.contains_key("catch_up") {
            set(t, "catch_up", Some(true));
        }
        let mut list = ArrayOfTables::new();
        let ours = [(PLAN, server::describe()), ("programs.txt", dotfiles::list_programs(None))];
        let old = t.remove("databases").and_then(|d| d.into_array_of_tables().ok()).unwrap_or_default();
        for one in old {
            if !ours.iter().any(|(name, _)| one.get("name").and_then(Item::as_str) == Some(name)) {
                list.push(one);
            }
        }
        for (name, command) in ours {
            let mut one = Table::new();
            set(&mut one, "type", Some("command"));
            set(&mut one, "name", Some(name));
            set(&mut one, "command", Some(command));
            list.push(one);
        }
        t.insert("databases", Item::ArrayOfTables(list));
        // What someone has chosen stays.
        if !t.contains_key("retries") {
            set(t, "retries", Some(2));
        }
        if !t.contains_key("drill_schedule") {
            set(t, "drill_schedule", Some("@monthly"));
            set(t, "drill_include", texts(&["etc".to_string()]));
        }
        if !t.contains_key("retention") {
            set(t, "prune", Some(true));
            let keep = table(doc, &["jobs", server::JOB, "retention"])?;
            for (rule, n) in [("keep_daily", 14), ("keep_weekly", 8), ("keep_monthly", 12)] {
                set(keep, rule, Some(n));
            }
        }
        Ok(())
    })
}

/// Stop a job. Its backups stay.
pub async fn remove_job(runner: &JobRunner, name: &str) -> Result<()> {
    let _one = EDITING.lock().await;
    apply(runner, |doc| {
        table(doc, &["jobs"])?.remove(name).with_context(|| format!("unknown job '{name}'"))?;
        Ok(())
    })
}

// ---- alerts --------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertForm {
    /// `None`: keep the present one. Empty: none.
    webhook_url: Option<String>,
    webhook_on: WebhookOn,
    email: Option<MailForm>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailForm {
    server: String,
    port: Option<i64>,
    security: MailSecurity,
    username: Option<String>,
    /// `None`: keep the present one.
    password: Option<String>,
    from: String,
    to: Vec<String>,
    on: WebhookOn,
    report_schedule: Option<String>,
}

fn on(w: WebhookOn) -> &'static str {
    match w {
        WebhookOn::Always => "always",
        WebhookOn::Problems => "problems",
    }
}

fn security(s: MailSecurity) -> &'static str {
    match s {
        MailSecurity::Starttls => "starttls",
        MailSecurity::Tls => "tls",
        MailSecurity::None => "none",
    }
}

pub fn alert_values(config: &Config) -> Value {
    json!({
        "webhook": config.general.webhook_url.is_some(),
        "webhook_on": on(config.general.webhook_on),
        "email": config.email.as_ref().map(|m| json!({
            "server": m.server, "port": m.port, "security": security(m.security), "username": m.username,
            "has_password": m.password.is_some(), "from": m.from, "to": m.to, "on": on(m.on), "report_schedule": m.report_schedule,
        })),
    })
}

pub async fn save_alerts(runner: &JobRunner, form: AlertForm) -> Result<()> {
    let _one = EDITING.lock().await;
    let config = runner.config();
    let file = config_file(&config)?;
    let url = match form.webhook_url.as_deref().map(str::trim) {
        None => None,
        Some("") => Some(None),
        Some(u) => {
            if !(u.starts_with("https://") || u.starts_with("http://")) || reqwest::Url::parse(u).is_err() {
                bail!("the webhook address must start with https://");
            }
            Some(Some(reference(&save_secret(&file, "webhook.url", u)?)?))
        }
    };
    let password = match form.email.as_ref().and_then(|m| m.password.as_deref()) {
        None => None,
        Some("") => Some(None),
        Some(p) => Some(Some(reference(&save_secret(&file, "email.password", p)?)?)),
    };
    apply(runner, |doc| {
        let general = table(doc, &["general"])?;
        if let Some(url) = url {
            set(general, "webhook_url", url);
        }
        set(general, "webhook_on", Some(on(form.webhook_on)));
        let Some(m) = &form.email else {
            doc.remove("email");
            return Ok(());
        };
        let t = table(doc, &["email"])?;
        set(t, "server", Some(m.server.trim()));
        set(t, "port", m.port);
        set(t, "security", Some(security(m.security)));
        set(t, "username", filled(&m.username));
        if let Some(password) = password {
            set(t, "password", password);
        }
        set(t, "from", Some(m.from.trim()));
        t["to"] = value(texts(&m.to).context("enter at least one address to send to")?);
        set(t, "on", Some(on(m.on)));
        set(t, "report_schedule", filled(&m.report_schedule));
        Ok(())
    })
}

// ---- new accounts --------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignUpForm {
    /// Offer "Create an account" on the sign-in page.
    open: bool,
    /// Only for people with an address at these domains. Empty: anyone may ask.
    domains: Vec<String>,
    role: crate::users::Role,
}

pub fn sign_up_values(config: &Config) -> Value {
    json!({
        "open": config.web.sign_up.unwrap_or(true),
        "domains": config.web.sign_up_domains,
        "role": config.web.sign_up_role.unwrap_or(crate::users::Role::Viewer),
        "mail": config.email.is_some(),
    })
}

pub async fn save_sign_up(runner: &JobRunner, form: SignUpForm) -> Result<()> {
    let _one = EDITING.lock().await;
    let domains: Vec<String> = form.domains.iter().map(|d| crate::domains::tidy(d)).collect();
    crate::domains::check_domains(&domains)?;
    if !domains.is_empty() && runner.config().email.is_none() {
        bail!("first set up e-mail under Alerts: cbr sends a code to each new address");
    }
    apply(runner, |doc| {
        let web = table(doc, &["web"])?;
        set(web, "sign_up", (!form.open).then_some(false));
        set(web, "sign_up_domains", texts(&domains));
        set(web, "sign_up_role", (!domains.is_empty()).then(|| form.role.to_string()));
        Ok(())
    })
}

// ---- folders -------------------------------------------------------------

/// Folders inside `path`, for choosing one.
pub fn folders(path: &str) -> Result<Value> {
    if path.is_empty() && cfg!(windows) {
        let drives: Vec<String> = ('A'..='Z').map(|d| format!("{d}:\\")).filter(|d| Path::new(d).exists()).collect();
        return Ok(json!({ "path": "", "parent": null, "folders": drives.iter().map(|d| json!({ "name": d, "path": d })).collect::<Vec<_>>() }));
    }
    let home = || std::env::var("HOME").ok().filter(|h| Path::new(h).is_dir()).unwrap_or_else(|| "/".into());
    let dir = PathBuf::from(if path.is_empty() { home() } else { path.into() });
    if !dir.is_absolute() {
        bail!("give the full path");
    }
    let mut list: Vec<(String, String)> = std::fs::read_dir(&dir)
        .with_context(|| format!("cannot open {}", dir.display()))?
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.path().to_str()?.to_string())))
        .collect();
    list.sort_by_key(|(name, _)| (name.starts_with('.'), name.to_lowercase()));
    list.truncate(1000);
    let parent = dir.parent().map(|p| p.display().to_string()).or(cfg!(windows).then(String::new));
    Ok(json!({
        "path": dir, "parent": parent,
        "folders": list.into_iter().map(|(name, path)| json!({ "name": name, "path": path })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_keep_comments_and_other_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("cbr.toml");
        let before = "# mine\n[repositories.r]\nbackend = 'fs' # near\noptions = { root = '/x' }\n\n[jobs.j]\nrepository = 'r'\nsources = ['/a']\npre_command = 'true' # keep\n";
        std::fs::write(&file, before).unwrap();
        edit(&file, |doc| {
            set(table(doc, &["jobs", "j"])?, "schedule", Some("0 1 * * *"));
            set(table(doc, &["repositories", "r"])?, "backend", Some("local"));
            Ok(())
        })
        .unwrap();
        let after = std::fs::read_to_string(&file).unwrap();
        for part in ["# mine", "\"local\" # near", "'true' # keep", "schedule = \"0 1 * * *\""] {
            assert!(after.contains(part), "{part}: {after}");
        }
        assert_eq!(std::fs::read_to_string(tmp.path().join("cbr.toml.bak")).unwrap(), before);
        assert!(edit(&file, |doc| { doc["jobs"]["j"]["repository"] = value("nope"); Ok(()) }).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), after, "a bad change is not written");
    }

    #[test]
    fn secrets_are_private_and_never_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("cbr.toml");
        let path = save_secret(&file, "r.password", "first").unwrap();
        save_secret(&file, "r.password", "second").unwrap();
        assert_eq!(crate::config::expand_env(&reference(&path).unwrap()).unwrap(), "second");
        let kept: Vec<String> = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap()).collect();
        assert!(kept.contains(&"first\n".to_string()), "{kept:?}");
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);
        let (a, b) = (new_password(), new_password());
        assert!(a.len() == 29 && a != b);
    }

    #[test]
    fn a_job_for_the_whole_server() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("cbr.toml");
        std::fs::write(&file, "[repositories.nas]\nbackend = \"fs\"\noptions = { root = \"/mnt/nas\" }\n[jobs.server]\nrepository = \"old\"\nsources = [\"/\", \"/srv/share\"]\nschedule = \"0 23 * * 6\"\nlocal_only = true\nretries = 0\n[[jobs.server.databases]]\ntype = \"command\"\nname = \"system.txt\"\ncommand = \"old\"\n[jobs.server.retention]\nkeep_daily = 3\n").unwrap();
        let c = set_server(&file, &["/mnt/nas".into()], "nas", None).unwrap();
        let job = &c.jobs["server"];
        assert_eq!((job.schedule.as_deref(), job.sources.len()), (Some("0 23 * * 6"), 2), "what someone chose stays");
        assert!(job.local_only && job.exclude.contains(&"/mnt/nas/*".to_string()));
        assert_eq!((job.repository.as_str(), job.retries, job.databases.len()), ("nas", 0, 2));
        assert_eq!(job.retention.as_ref().unwrap().keep_daily, Some(3), "what someone chose stays");
        assert_eq!(job.databases[0].command.as_deref(), Some(crate::server::describe().as_str()));
        let c = set_server(&file, &[], "nas", Some("0 4 * * *")).unwrap();
        assert_eq!(c.jobs["server"].schedule.as_deref(), Some("0 4 * * *"));
    }

    #[test]
    fn a_job_that_only_has_the_name_server_is_not_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("cbr.toml");
        let text = "[repositories.nas]\nbackend = \"fs\"\noptions = { root = \"/mnt/nas\" }\n[jobs.server]\nrepository = \"nas\"\nsources = [\"/srv/app\"]\n";
        std::fs::write(&file, text).unwrap();
        assert!(set_server(&file, &[], "nas", None).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn a_second_time_keeps_what_was_added_to_the_server_job() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("cbr.toml");
        std::fs::write(&file, "[repositories.nas]\nbackend = \"fs\"\noptions = { root = \"/mnt/nas\" }\n[jobs.server]\nrepository = \"nas\"\none_file_system = true\nlocal_only = true\nexclude = [\"/scratch/*\", \"/tmp/*\"]\n[[jobs.server.databases]]\ntype = \"command\"\nname = \"system.txt\"\ncommand = \"old\"\n[[jobs.server.databases]]\ntype = \"postgresql\"\ndatabase = \"shop\"\n").unwrap();
        for _ in 0..2 {
            let c = set_server(&file, &["/mnt/nas".into()], "nas", None).unwrap();
            assert_eq!(c.jobs["server"].schedule.as_deref(), Some(crate::server::SCHEDULE));
            let job = &c.jobs["server"];
            let count = |p: &str| job.exclude.iter().filter(|e| *e == p).count();
            assert_eq!((count("/scratch/*"), count("/tmp/*"), count("/mnt/nas/*")), (1, 1, 1));
            assert_eq!(job.databases.iter().filter(|d| d.database.as_deref() == Some("shop")).count(), 1);
            assert_eq!(job.databases.len(), 3);
            assert!(job.local_only && !job.one_file_system);
        }
    }

    #[test]
    fn prepares_a_new_installation_once() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("new/cbr.toml");
        let (listen, token) = prepare(&file).unwrap();
        assert_eq!((listen.as_str(), token.len()), ("127.0.0.1:8484", 48));
        assert_eq!(prepare(&file).unwrap().1, token);
        assert!(Config::load(&file).unwrap().web.manage);
        assert!(!std::fs::read_to_string(&file).unwrap().contains(&token), "the token is not in the config");
    }
}

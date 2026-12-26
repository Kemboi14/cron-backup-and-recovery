//! Consistent backups of running databases, made with each database's own tools.
//!
//! Tools that can write to standard output are streamed straight into the repository, so no
//! disk space is needed. SQLite and Redis dumps go through a private temporary folder. SAP HANA and SQL Server write their backup files on the server
//! themselves; those are read from a staging folder and deleted afterwards.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use tracing::{info, warn};

/// Top-level folder of a snapshot that holds the dumps.
pub const DIR: &str = "databases";

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[serde(alias = "postgres")]
    Postgresql,
    Mysql,
    Mariadb,
    #[serde(alias = "mongo")]
    Mongodb,
    #[serde(alias = "valkey")]
    Redis,
    Sqlite,
    #[serde(alias = "sqlserver")]
    Mssql,
    #[serde(alias = "saphana", alias = "sap-hana")]
    Hana,
    /// Any command that writes a backup to standard output.
    #[default]
    Command,
}

impl Kind {
    fn dir(self) -> &'static str {
        match self {
            Kind::Postgresql => "postgresql",
            Kind::Mysql => "mysql",
            Kind::Mariadb => "mariadb",
            Kind::Mongodb => "mongodb",
            Kind::Redis => "redis",
            Kind::Sqlite => "sqlite",
            Kind::Mssql => "mssql",
            Kind::Hana => "hana",
            Kind::Command => "command",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Kind::Postgresql => "PostgreSQL",
            Kind::Mysql => "MySQL",
            Kind::Mariadb => "MariaDB",
            Kind::Mongodb => "MongoDB",
            Kind::Redis => "Redis",
            Kind::Sqlite => "SQLite",
            Kind::Mssql => "SQL Server",
            Kind::Hana => "SAP HANA",
            Kind::Command => "Command",
        }
    }
}

/// One `[[jobs.NAME.databases]]` entry.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    #[serde(rename = "type")]
    pub kind: Kind,
    /// Name of the dump in the snapshot. Default: the database name, or "all".
    pub name: Option<String>,
    /// Database to back up. Unset = all of them, where the database supports that.
    pub database: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    /// May be `${ENV_VAR}`. Never passed on a command line.
    pub password: Option<String>,
    /// SAP HANA: key made with `hdbuserstore`.
    pub user_key: Option<String>,
    /// SQLite: the database file.
    pub path: Option<PathBuf>,
    /// SAP HANA and SQL Server: folder the database server can write to and cbr can read.
    pub staging_dir: Option<PathBuf>,
    /// Type "command": the shell command.
    pub command: Option<String>,
    /// The database tool, if it is not in PATH.
    pub program: Option<String>,
    /// More arguments for the database tool.
    #[serde(default)]
    pub args: Vec<String>,
    /// Run the tool as this system user (cbr must run as root; not on Windows).
    pub run_as: Option<String>,
}

/// Saves content under a path in the snapshot; returns its size.
pub type Store<'a> = &'a mut dyn FnMut(&str, &mut dyn Read) -> Result<u64>;

/// What to run and where its backup appears.
struct Plan {
    argv: Vec<OsString>,
    env: Vec<(&'static str, String)>,
    output: Output,
    /// Removed when the dump is over.
    cleanup: Vec<Cleanup>,
}

enum Output {
    Stdout,
    /// Files in `dir` whose name starts with `prefix`.
    Files { dir: PathBuf, prefix: String },
}

enum Cleanup {
    Prefix(PathBuf, String),
    Dir(PathBuf),
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        match self {
            Cleanup::Prefix(dir, prefix) => {
                for path in staged_files(dir, prefix).unwrap_or_default() {
                    if let Err(e) = std::fs::remove_file(&path) {
                        warn!("cannot delete the staged file {}: {e}", path.display());
                    }
                }
            }
            Cleanup::Dir(dir) => {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

fn staged_files(dir: &Path, prefix: &str) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(prefix) && entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

/// A folder in the temporary directory that only the current user can open.
fn private_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("cbr-{}", crate::repo::Repo::new_snapshot_id()));
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

fn is_plain(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl DatabaseConfig {
    /// Name of the dump, safe to use as a file name.
    fn file_stem(&self) -> String {
        let name = self.name.clone().or_else(|| self.database.clone()).unwrap_or_else(|| {
            let file = self.path.as_ref().and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().into_owned());
            file.unwrap_or_else(|| "all".into())
        });
        let safe: String = name
            .chars()
            .map(|c| if c.is_alphanumeric() || "._- ".contains(c) { c } else { '_' })
            .collect();
        if safe.trim_matches(['.', ' ']).is_empty() { "_".into() } else { safe }
    }

    /// Path of the dump in the snapshot (a folder for SAP HANA and SQL Server).
    pub fn repo_path(&self) -> String {
        let ext = match self.kind {
            Kind::Postgresql if self.database.is_some() => ".dump",
            Kind::Postgresql | Kind::Mysql | Kind::Mariadb => ".sql",
            Kind::Mongodb => ".archive",
            Kind::Redis => ".rdb",
            Kind::Sqlite => ".db",
            Kind::Mssql | Kind::Hana | Kind::Command => "",
        };
        format!("{DIR}/{}/{}{ext}", self.kind.dir(), self.file_stem())
    }

    /// For people: "PostgreSQL shop".
    pub fn label(&self) -> String {
        format!("{} {}", self.kind.title(), self.file_stem())
    }

    pub fn validate(&self) -> Result<()> {
        let need = |set: bool, what: &str| match set {
            true => Ok(()),
            false => Err(anyhow!("a {} database needs `{what}`", self.kind.title())),
        };
        if self.run_as.is_some() && matches!(self.kind, Kind::Sqlite | Kind::Redis | Kind::Mongodb) {
            bail!("`run_as` is not supported for {}", self.kind.title()); // uses a private folder
        }
        match self.kind {
            Kind::Sqlite => {
                need(self.path.is_some(), "path")?;
            }
            Kind::Hana => {
                need(self.user_key.is_some(), "user_key")?;
                need(self.staging_dir.is_some(), "staging_dir")?;
                if self.database.as_ref().is_some_and(|d| !is_plain(d)) {
                    bail!("a SAP HANA tenant name has only letters, digits and _");
                }
            }
            Kind::Mssql => {
                need(self.database.is_some(), "database")?;
                need(self.staging_dir.is_some(), "staging_dir")?;
            }
            Kind::Command => {
                need(self.command.is_some(), "command")?;
                need(self.name.is_some(), "name")?;
            }
            _ => {}
        }
        for (set, what, used) in [
            (self.command.is_some(), "command", self.kind == Kind::Command),
            (self.path.is_some(), "path", self.kind == Kind::Sqlite),
            (self.user_key.is_some(), "user_key", self.kind == Kind::Hana),
            (self.staging_dir.is_some(), "staging_dir", matches!(self.kind, Kind::Hana | Kind::Mssql)),
            (self.password.is_some(), "password", !matches!(self.kind, Kind::Hana | Kind::Sqlite | Kind::Command)),
        ] {
            if set && !used {
                bail!("`{what}` is not used for {}", self.kind.title());
            }
        }
        if let Some(dir) = &self.staging_dir {
            let text = dir.to_string_lossy();
            // Windows paths are allowed everywhere: the server may be another machine.
            let absolute = dir.is_absolute() || text.starts_with("\\\\") || text.get(1..3) == Some(":\\");
            if !absolute || text.contains(['\'', '"', '\n']) {
                bail!("staging_dir must be an absolute path without quotes");
            }
        }
        if self.run_as.is_some() && cfg!(windows) {
            bail!("`run_as` is not available on Windows");
        }
        Ok(())
    }

    fn plan(&self) -> Result<Plan> {
        let password = self.password.as_deref().map(crate::config::expand_env).transpose()?;
        let mut env = Vec::new();
        let mut cleanup = Vec::new();
        let mut output = Output::Stdout;
        let mut args: Vec<String> = Vec::new();
        // Adds "--flag=value" for each option that is set.
        let mut connect = |host: &str, port: &str, user: &str| {
            let port_value = self.port.map(|p| p.to_string());
            for (flag, value) in [(host, &self.host), (port, &port_value), (user, &self.user)] {
                if let Some(v) = value {
                    args.push(format!("{flag}={v}"));
                }
            }
        };
        let program = match self.kind {
            Kind::Postgresql => {
                connect("--host", "--port", "--username");
                args.push("--no-password".into()); // fail instead of asking
                env.extend(password.map(|p| ("PGPASSWORD", p)));
                match &self.database {
                    // Not compressed: cbr compresses, and only finds repeated data in plain dumps.
                    Some(db) => {
                        args.extend(["--format=custom".into(), "--compress=0".into(), format!("--dbname={db}")]);
                        "pg_dump"
                    }
                    None => "pg_dumpall",
                }
            }
            Kind::Mysql | Kind::Mariadb => {
                connect("--host", "--port", "--user");
                env.extend(password.map(|p| ("MYSQL_PWD", p)));
                args.extend(
                    ["--single-transaction", "--quick", "--routines", "--events", "--triggers", "--hex-blob",
                     "--no-tablespaces", "--skip-dump-date"].map(String::from),
                );
                match &self.database {
                    Some(db) => args.extend(["--databases".into(), "--".into(), db.clone()]),
                    None => args.push("--all-databases".into()),
                }
                if self.kind == Kind::Mysql { "mysqldump" } else { "mariadb-dump" }
            }
            Kind::Mongodb => {
                connect("--host", "--port", "--username");
                args.push("--archive".into());
                args.extend(self.database.as_ref().map(|db| format!("--db={db}")));
                if let Some(p) = password {
                    let dir = private_dir()?;
                    cleanup.push(Cleanup::Dir(dir.clone()));
                    let file = dir.join("mongo.yaml");
                    // A JSON string is also a YAML string.
                    std::fs::write(&file, format!("password: {}\n", serde_json::to_string(&p)?))?;
                    args.push(format!("--config={}", file.display()));
                }
                "mongodump"
            }
            Kind::Redis => {
                for (flag, v) in [("-h", self.host.clone()), ("-p", self.port.map(|p| p.to_string())), ("--user", self.user.clone())] {
                    args.extend(v.into_iter().flat_map(|v| [flag.to_string(), v]));
                }
                env.extend(password.map(|p| ("REDISCLI_AUTH", p)));
                // Not to standard output: redis-cli then leaves its end marker in the dump.
                let dir = private_dir()?;
                cleanup.push(Cleanup::Dir(dir.clone()));
                args.extend(["--rdb".into(), dir.join("dump.rdb").to_str().context("unusable temporary directory")?.into()]);
                output = Output::Files { dir, prefix: "dump.rdb".into() };
                "redis-cli"
            }
            Kind::Sqlite => {
                let path = self.path.as_ref().context("no path")?;
                if !path.is_file() {
                    bail!("{} does not exist", path.display()); // sqlite3 would create it
                }
                let dir = private_dir()?;
                cleanup.push(Cleanup::Dir(dir.clone()));
                let copy = dir.join("copy.db");
                let copy = copy.to_str().filter(|p| !p.contains('\'')).context("unusable temporary directory")?;
                args.extend(["-cmd".into(), ".timeout 30000".into(), path.to_str().context("unusable path")?.into(), format!(".backup '{copy}'")]);
                output = Output::Files { dir, prefix: "copy.db".into() };
                "sqlite3"
            }
            Kind::Hana | Kind::Mssql => {
                let dir = self.staging_dir.clone().context("no staging_dir")?;
                if !dir.is_dir() {
                    bail!("the staging_dir {} does not exist", dir.display());
                }
                let id = crate::repo::Repo::new_snapshot_id();
                let prefix = format!("cbr_{}_{}", chrono::Utc::now().format("%Y%m%d_%H%M%S"), &id[..8]);
                let target = dir.join(&prefix);
                let target = target.to_str().context("unusable staging_dir")?;
                cleanup.push(Cleanup::Prefix(dir.clone(), prefix.clone()));
                output = Output::Files { dir: dir.clone(), prefix: prefix.clone() };
                if self.kind == Kind::Hana {
                    let tenant = self.database.as_ref().map(|d| format!("FOR {d} ")).unwrap_or_default();
                    // -E: exit with this code after an SQL error.
                    args.extend(["-U".into(), self.user_key.clone().context("no user_key")?, "-E".into(), "3".into()]);
                    args.extend(self.args.iter().cloned());
                    args.push(format!("BACKUP DATA {tenant}USING FILE ('{target}')"));
                    "hdbsql"
                } else {
                    let host = self.host.as_deref().unwrap_or("localhost");
                    args.push("-S".into());
                    args.push(self.port.map(|p| format!("{host},{p}")).unwrap_or(host.into()));
                    match &self.user {
                        Some(u) => args.extend(["-U".into(), u.clone()]),
                        None => args.push("-E".into()), // Windows sign-in
                    }
                    env.extend(password.map(|p| ("SQLCMDPASSWORD", p)));
                    args.extend(self.args.iter().cloned());
                    let db = self.database.as_ref().context("no database")?.replace(']', "]]");
                    // COPY_ONLY: leave the log and differential chains of other backups alone.
                    // -b: exit with an error if the backup fails. -x: `$(x)` is not a variable.
                    args.extend(["-b".into(), "-x".into(), "-Q".into(), format!(
                        "BACKUP DATABASE [{db}] TO DISK = N'{target}.bak' WITH COPY_ONLY, CHECKSUM, NO_COMPRESSION, INIT"
                    )]);
                    "sqlcmd"
                }
            }
            Kind::Command => "",
        };
        let mut argv: Vec<OsString> = Vec::new();
        if let Some(user) = &self.run_as {
            argv.extend(["runuser", "-u", user, "--"].map(OsString::from));
            env.extend(home_of(user).map(|h| ("HOME", h)));
        }
        if self.kind == Kind::Command {
            let command = self.command.as_ref().context("no command")?;
            let shell = if cfg!(windows) { ["cmd", "/C"] } else { ["sh", "-c"] };
            argv.extend(shell.map(OsString::from));
            argv.push(command.into());
        } else {
            argv.push(self.program.as_deref().unwrap_or(program).into());
            if !matches!(self.kind, Kind::Hana | Kind::Mssql) {
                // First, as names of databases and files come last.
                argv.extend(self.args.iter().map(OsString::from));
            }
            argv.extend(args.into_iter().map(OsString::from));
        }
        Ok(Plan { argv, env, output, cleanup })
    }
}

#[cfg(unix)]
fn home_of(user: &str) -> Option<String> {
    let name = std::ffi::CString::new(user).ok()?;
    // SAFETY: the result is only read before any other passwd call of this thread; dumps
    // run one at a time.
    unsafe {
        let entry = libc::getpwnam(name.as_ptr());
        if entry.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr((*entry).pw_dir).to_string_lossy().into_owned())
    }
}

#[cfg(not(unix))]
fn home_of(_user: &str) -> Option<String> {
    None
}

/// A shell command on Windows must reach `cmd` unchanged, without the usual quoting.
pub(crate) fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        // With /S, cmd removes exactly the outer quotes.
        c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{command}\""));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    }
}

/// Stops the tool if the backup ends early.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Copy a tool's messages to our error output; returns the last lines.
fn forward(input: impl Read) -> Vec<String> {
    let mut tail = VecDeque::new();
    let mut reader = std::io::BufReader::new(input);
    let mut line = Vec::new();
    while matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
        let _ = std::io::stderr().write_all(&line);
        let text = String::from_utf8_lossy(&line).trim_end().chars().take(500).collect::<String>();
        if !text.is_empty() {
            if tail.len() == 5 {
                tail.pop_front();
            }
            tail.push_back(text);
        }
        line.clear();
    }
    tail.into()
}

/// hdbsql reports SQL errors as "* 447: message".
fn sql_error(lines: &[String]) -> bool {
    lines.iter().any(|l| {
        l.strip_prefix("* ").and_then(|r| r.split_once(':')).is_some_and(|(code, _)| {
            code.trim_start_matches('-').parse::<u32>().is_ok_and(|c| c != 0)
        })
    })
}

/// Back up one database. `store` gets the snapshot path and content of each file and
/// returns its size.
/// An error means that what was stored so far is not usable.
pub fn dump(db: &DatabaseConfig, store: Store<'_>) -> Result<()> {
    dump_inner(db, store).with_context(|| format!("backing up {}", db.label()))
}

fn dump_inner(db: &DatabaseConfig, store: Store<'_>) -> Result<()> {
    let plan = db.plan()?;
    let tool = plan.argv[0].to_string_lossy().into_owned();
    info!("backing up {}", db.label());
    let mut command = match (&db.command, &db.run_as) {
        (Some(c), None) => shell_command(c),
        _ => {
            let mut c = Command::new(&plan.argv[0]);
            c.args(&plan.argv[1..]);
            c
        }
    };
    command.envs(plan.env.iter().map(|(k, v)| (k, v)));
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = Running(command.spawn().with_context(|| {
        format!("cannot start '{tool}' (is it installed? `program` sets its full path)")
    })?);
    let mut stdout = child.0.stdout.take().context("no output")?;
    let stderr = child.0.stderr.take().context("no error output")?;
    let messages = std::thread::spawn(move || forward(stderr));

    let mut lines = Vec::new();
    let mut size = 0;
    match &plan.output {
        Output::Stdout => size = store(&db.repo_path(), &mut stdout)?,
        Output::Files { .. } => lines = forward(&mut stdout),
    }
    drop(stdout);
    let status = child.0.wait()?;
    lines.extend(messages.join().unwrap_or_default());
    if !status.success() || (db.kind == Kind::Hana && sql_error(&lines)) {
        let detail = if lines.is_empty() { String::new() } else { format!(":\n{}", lines.join("\n")) };
        bail!("'{tool}' failed with {status}{detail}");
    }
    if let Output::Files { dir, prefix } = &plan.output {
        let files = staged_files(dir, prefix)?;
        if files.is_empty() {
            bail!("'{tool}' reported success but left no backup in {}", dir.display());
        }
        for path in files {
            let mut file = std::fs::File::open(&path).with_context(|| format!("reading {}", path.display()))?;
            let target = match db.kind {
                Kind::Sqlite | Kind::Redis => db.repo_path(),
                // Keep the names: SAP HANA recovers from files with a common prefix.
                _ => format!("{}/{}", db.repo_path(), path.file_name().unwrap_or_default().to_string_lossy()),
            };
            size += store(&target, &mut file)?;
        }
    }
    if size == 0 {
        bail!("the dump is empty");
    }
    drop(plan.cleanup);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(db: &DatabaseConfig) -> String {
        let plan = db.plan().unwrap();
        plan.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn passwords_stay_off_the_command_line() {
        for kind in [Kind::Postgresql, Kind::Mysql, Kind::Mariadb, Kind::Mongodb, Kind::Redis, Kind::Mssql] {
            let db = DatabaseConfig {
                kind,
                user: Some("u".into()),
                password: Some("s3cret".into()),
                database: Some("shop".into()),
                staging_dir: (kind == Kind::Mssql).then(std::env::temp_dir),
                ..Default::default()
            };
            db.validate().unwrap();
            assert!(!args(&db).contains("s3cret"), "{kind:?}");
        }
    }

    #[test]
    fn hana_and_sql_server_statements() {
        let mut db = DatabaseConfig {
            kind: Kind::Hana,
            user_key: Some("BACKUP".into()),
            staging_dir: Some(std::env::temp_dir()),
            ..Default::default()
        };
        db.validate().unwrap();
        assert!(args(&db).starts_with("hdbsql -U BACKUP -E 3 BACKUP DATA USING FILE ('"));
        db.database = Some("HDB".into());
        assert!(args(&db).contains("BACKUP DATA FOR HDB USING FILE ('"));
        db.database = Some("X'; DROP".into());
        assert!(db.validate().is_err());
        assert!(sql_error(&["* 447: backup could not be completed".into()]));
        assert!(!sql_error(&["0 rows affected (overall time 5 s)".into()]));

        let db = DatabaseConfig {
            kind: Kind::Mssql,
            database: Some("a]b".into()),
            staging_dir: Some(std::env::temp_dir()),
            ..Default::default()
        };
        assert!(args(&db).contains("BACKUP DATABASE [a]]b] TO DISK"));
    }

    #[test]
    fn dump_names_cannot_leave_their_folder() {
        let db = DatabaseConfig { name: Some("../../etc/x".into()), ..Default::default() };
        assert_eq!(db.repo_path(), "databases/command/.._.._etc_x");
        let db = DatabaseConfig { name: Some("..".into()), ..Default::default() };
        assert_eq!(db.repo_path(), "databases/command/_");
    }
}

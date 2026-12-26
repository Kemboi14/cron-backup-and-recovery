//! SFTP storage through the system's `ssh` program, on Linux and Windows.
//!
//! `ssh` takes care of keys, agents, known hosts and `~/.ssh/config`; the SFTP protocol runs
//! over its standard input and output. The connection ends together with this process.

use anyhow::{bail, Context};
use opendal::raw::*;
use opendal::{Buffer, Capability, EntryMode, Error, ErrorKind, Metadata, Operator, OperatorBuilder, Result};
use openssh_sftp_client::error::SftpErrorKind;
use openssh_sftp_client::file::TokioCompatFile;
use openssh_sftp_client::metadata::MetaData;
use openssh_sftp_client::{Error as SftpError, Sftp, SftpOptions};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::SeekFrom;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::{Child, Command};

pub const OPTIONS: &[&str] =
    &["endpoint", "root", "user", "key", "known_hosts_strategy", "ssh_args", "enable_copy"];

/// Build the storage operator. Connects on first use.
pub fn operator(options: &BTreeMap<String, String>) -> anyhow::Result<Operator> {
    if let Some(unknown) = options.keys().find(|k| !OPTIONS.contains(&k.as_str())) {
        bail!("unknown sftp option '{unknown}' (known: {})", OPTIONS.join(", "));
    }
    let endpoint = options.get("endpoint").context("the sftp backend needs an 'endpoint' option")?;
    if endpoint.is_empty() || endpoint.starts_with('-') || endpoint.contains(char::is_whitespace) {
        bail!("invalid sftp endpoint '{endpoint}'");
    }
    let mut args: Vec<String> = Vec::new();
    let mut set = |option: &str| args.extend(["-o".to_string(), option.to_string()]);
    set("BatchMode=yes"); // never ask
    if !cfg!(windows) {
        // With this, ssh.exe does not try the next address of a host. `connect` has a limit too.
        set("ConnectTimeout=30");
    }
    set("ServerAliveInterval=15");
    set("ServerAliveCountMax=4");
    set(match options.get("known_hosts_strategy").map(|s| s.to_lowercase()).as_deref() {
        None | Some("strict") => "StrictHostKeyChecking=yes",
        Some("add") => "StrictHostKeyChecking=accept-new",
        Some("accept") => "StrictHostKeyChecking=no",
        Some(other) => bail!("unknown known_hosts_strategy '{other}' (strict, add or accept)"),
    });
    if let Some(key) = options.get("key") {
        args.extend(["-i".into(), key.clone()]);
    }
    if let Some(user) = options.get("user") {
        args.extend(["-l".into(), user.clone()]);
    }
    args.extend(options.get("ssh_args").iter().flat_map(|a| a.split_whitespace()).map(String::from));
    // No terminal, agent or X11 forwarding; "sftp" is a subsystem.
    args.extend(["-T", "-a", "-x", "-s", "--"].map(String::from));
    args.extend([endpoint.clone(), "sftp".into()]);

    let root = normalize_root(options.get("root").map_or("/", String::as_str));
    let info = AccessorInfo::default();
    info.set_scheme("sftp").set_root(&root).set_native_capability(Capability {
        stat: true,
        read: true,
        write: true,
        write_can_multi: true,
        create_dir: true,
        delete: true,
        list: true,
        rename: true,
        shared: true,
        ..Default::default()
    });
    let core = Core { args, root, connection: Default::default(), folders: Default::default() };
    Ok(OperatorBuilder::new(Backend { info: Arc::new(info), core: Arc::new(core) }).finish())
}

struct Connection {
    sftp: Sftp,
    /// Killed when dropped.
    _ssh: Child,
}

struct Core {
    args: Vec<String>,
    root: String,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
    /// Folders known to exist.
    folders: Mutex<HashSet<String>>,
}

fn convert(e: SftpError) -> Error {
    let kind = match &e {
        SftpError::SftpError(SftpErrorKind::NoSuchFile, _) => ErrorKind::NotFound,
        SftpError::SftpError(SftpErrorKind::PermDenied, _) => ErrorKind::PermissionDenied,
        SftpError::SftpError(SftpErrorKind::OpUnsupported, _) => ErrorKind::Unsupported,
        _ => ErrorKind::Unexpected,
    };
    let err = Error::new(kind, "sftp error").set_source(e);
    if kind == ErrorKind::Unexpected { err.set_temporary() } else { err }
}

fn convert_io(e: std::io::Error) -> Error {
    match e.get_ref().and_then(|inner| inner.downcast_ref::<SftpError>()) {
        Some(SftpError::SftpError(SftpErrorKind::PermDenied, _)) => Error::new(ErrorKind::PermissionDenied, "sftp error").set_source(e),
        _ => Error::new(ErrorKind::Unexpected, "sftp error").set_source(e).set_temporary(),
    }
}

impl Core {
    fn path(&self, path: &str) -> String {
        format!("{}{}", self.root, path.trim_start_matches('/')).trim_end_matches('/').to_string()
    }

    async fn connect(&self) -> Result<Arc<Connection>> {
        let mut slot = self.connection.lock().await;
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let mut ssh = Command::new("ssh")
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| Error::new(ErrorKind::Unexpected, "cannot start the ssh program; is it installed?").set_source(e))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (ssh.stdin.take(), ssh.stdout.take(), ssh.stderr.take()) else {
            return Err(Error::new(ErrorKind::Unexpected, "ssh has no pipes"));
        };
        let messages = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            let mut tail = VecDeque::new();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!("ssh: {line}");
                if tail.len() == 5 {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
            Vec::from(tail).join("; ")
        });
        let sftp = tokio::time::timeout(Duration::from_secs(60), Sftp::new(stdin, stdout, SftpOptions::new())).await;
        match sftp {
            Ok(Ok(sftp)) => {
                let connection = Arc::new(Connection { sftp, _ssh: ssh });
                *slot = Some(connection.clone());
                Ok(connection)
            }
            failed => {
                let _ = tokio::time::timeout(Duration::from_secs(2), ssh.wait()).await;
                let _ = ssh.start_kill();
                let text = match tokio::time::timeout(Duration::from_secs(2), messages).await {
                    Ok(Ok(text)) if !text.is_empty() => text,
                    _ => match failed {
                        Ok(Err(e)) => e.to_string(),
                        _ => "no answer".into(),
                    },
                };
                let permanent = ["Permission denied", "Host key verification failed", "not resolve", "subsystem request failed", "Bad "];
                let err = Error::new(ErrorKind::Unexpected, format!("ssh connection failed: {text}"));
                Err(if permanent.iter().any(|p| text.contains(p)) { err } else { err.set_temporary() })
            }
        }
    }

    /// After an error that is not an answer from the server, the next call connects again.
    async fn check<T>(&self, used: &Arc<Connection>, res: Result<T>) -> Result<T> {
        if res.as_ref().is_err_and(Error::is_temporary) {
            let mut slot = self.connection.lock().await;
            if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, used)) {
                *slot = None;
            }
            self.folders.lock().unwrap().clear();
        }
        res
    }

    /// Create a folder and its parents.
    async fn create_folder(&self, c: &Connection, path: &str) -> Result<()> {
        if self.folders.lock().unwrap().contains(path) {
            return Ok(());
        }
        let ends = path.match_indices('/').map(|(i, _)| i).chain([path.len()]).filter(|i| *i > 0);
        for end in ends {
            match c.sftp.fs().create_dir(&path[..end]).await {
                Ok(()) | Err(SftpError::SftpError(..)) => {} // probably exists; using it will tell
                Err(e) => return Err(convert(e)),
            }
        }
        self.folders.lock().unwrap().insert(path.to_string());
        Ok(())
    }

    async fn create_parent(&self, c: &Connection, path: &str) -> Result<()> {
        match path.rsplit_once('/') {
            Some((dir, _)) if !dir.is_empty() => self.create_folder(c, dir).await,
            _ => Ok(()),
        }
    }
}

fn metadata(m: &MetaData) -> Metadata {
    let mode = match m.file_type() {
        Some(t) if t.is_file() => EntryMode::FILE,
        Some(t) if t.is_dir() => EntryMode::DIR,
        _ => EntryMode::Unknown,
    };
    let mut out = Metadata::new(mode);
    out.set_content_length(m.len().unwrap_or(0));
    if let Some(t) = m.modified() {
        out.set_last_modified(t.as_system_time().into());
    }
    out
}

#[derive(Clone)]
struct Backend {
    info: Arc<AccessorInfo>,
    core: Arc<Core>,
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sftp").field("root", &self.core.root).finish()
    }
}

impl Access for Backend {
    type Reader = Buffer;
    type Writer = Writer;
    type Lister = Lister;
    type Deleter = oio::OneShotDeleter<Deleter>;

    fn info(&self) -> Arc<AccessorInfo> {
        self.info.clone()
    }

    async fn create_dir(&self, path: &str, _: OpCreateDir) -> Result<RpCreateDir> {
        let c = self.core.connect().await?;
        let res = self.core.create_folder(&c, &self.core.path(path)).await;
        self.core.check(&c, res).await.map(|()| RpCreateDir::default())
    }

    async fn stat(&self, path: &str, _: OpStat) -> Result<RpStat> {
        let c = self.core.connect().await?;
        let res = c.sftp.fs().metadata(self.core.path(path)).await.map_err(convert);
        Ok(RpStat::new(metadata(&self.core.check(&c, res).await?)))
    }

    /// Reads everything at once: cbr's objects are small.
    async fn read(&self, path: &str, args: OpRead) -> Result<(RpRead, Buffer)> {
        let c = self.core.connect().await?;
        let res = async {
            let file = c.sftp.open(self.core.path(path)).await.map_err(convert)?;
            let mut file = Box::pin(TokioCompatFile::new(file));
            let range = args.range();
            if range.offset() > 0 {
                file.seek(SeekFrom::Start(range.offset())).await.map_err(convert_io)?;
            }
            let mut data = Vec::new();
            file.take(range.size().unwrap_or(u64::MAX)).read_to_end(&mut data).await.map_err(convert_io)?;
            Ok(Buffer::from(data))
        }
        .await;
        Ok((RpRead::default(), self.core.check(&c, res).await?))
    }

    async fn write(&self, path: &str, _: OpWrite) -> Result<(RpWrite, Writer)> {
        let c = self.core.connect().await?;
        let path = self.core.path(path);
        let res = async {
            self.core.create_parent(&c, &path).await?;
            c.sftp.options().write(true).create(true).truncate(true).open(&path).await.map_err(convert)
        }
        .await;
        if res.is_err() {
            self.core.folders.lock().unwrap().clear();
        }
        let file = self.core.check(&c, res).await?;
        Ok((RpWrite::default(), Writer { core: self.core.clone(), connection: c, file: Box::pin(TokioCompatFile::new(file)) }))
    }

    async fn delete(&self) -> Result<(RpDelete, Self::Deleter)> {
        Ok((RpDelete::default(), oio::OneShotDeleter::new(Deleter(self.core.clone()))))
    }

    async fn list(&self, path: &str, _: OpList) -> Result<(RpList, Lister)> {
        let c = self.core.connect().await?;
        let prefix = path.trim_start_matches('/').to_string();
        let res = async {
            let mut entries = VecDeque::new();
            let dir = match c.sftp.fs().open_dir(self.core.path(path)).await {
                Err(SftpError::SftpError(SftpErrorKind::NoSuchFile, _)) => return Ok(entries),
                dir => dir.map_err(convert)?,
            };
            let mut dir = Box::pin(dir.read_dir());
            while let Some(entry) = futures::StreamExt::next(&mut dir).await {
                let entry = entry.map_err(convert)?;
                let Some(name) = entry.filename().to_str() else { continue }; // not one of ours
                let meta = metadata(&entry.metadata());
                match name {
                    ".." => {}
                    "." => entries.push_back(oio::Entry::new(if prefix.is_empty() { "/" } else { &prefix }, meta)),
                    _ => {
                        let slash = if meta.is_dir() { "/" } else { "" };
                        entries.push_back(oio::Entry::new(&format!("{prefix}{name}{slash}"), meta));
                    }
                }
            }
            Ok(entries)
        }
        .await;
        Ok((RpList::default(), Lister(self.core.check(&c, res).await?)))
    }

    async fn rename(&self, from: &str, to: &str, _: OpRename) -> Result<RpRename> {
        let c = self.core.connect().await?;
        let to = self.core.path(to);
        let res = async {
            self.core.create_parent(&c, &to).await?;
            c.sftp.fs().rename(self.core.path(from), &to).await.map_err(convert)
        }
        .await;
        if res.is_err() {
            self.core.folders.lock().unwrap().clear();
        }
        self.core.check(&c, res).await.map(|()| RpRename::default())
    }
}

pub struct Writer {
    core: Arc<Core>,
    connection: Arc<Connection>,
    file: std::pin::Pin<Box<TokioCompatFile>>,
}

impl oio::Write for Writer {
    async fn write(&mut self, data: Buffer) -> Result<()> {
        for part in data {
            let res = self.file.write_all(&part).await.map_err(convert_io);
            self.core.check(&self.connection, res).await?;
        }
        Ok(())
    }

    async fn close(&mut self) -> Result<Metadata> {
        let res = self.file.shutdown().await.map_err(convert_io);
        self.core.check(&self.connection, res).await?;
        Ok(Metadata::default())
    }

    async fn abort(&mut self) -> Result<()> {
        Ok(()) // cbr writes to a temporary name and deletes it after an error
    }
}

pub struct Lister(VecDeque<oio::Entry>);

impl oio::List for Lister {
    async fn next(&mut self) -> Result<Option<oio::Entry>> {
        Ok(self.0.pop_front())
    }
}

pub struct Deleter(Arc<Core>);

impl oio::OneShotDelete for Deleter {
    async fn delete_once(&self, path: String, _: OpDelete) -> Result<()> {
        let c = self.0.connect().await?;
        let full = self.0.path(&path);
        let res = if path.ends_with('/') {
            self.0.folders.lock().unwrap().clear();
            c.sftp.fs().remove_dir(full).await
        } else {
            c.sftp.fs().remove_file(full).await
        };
        let res = match res {
            Err(SftpError::SftpError(SftpErrorKind::NoSuchFile, _)) => Ok(()),
            other => other.map_err(convert),
        };
        self.0.check(&c, res).await
    }
}

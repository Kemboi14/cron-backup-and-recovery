//! SAP HANA's "Backint" interface: HANA itself calls cbr to store and fetch its backups.
//!
//! EXPERIMENTAL. SAP does not publish the specification. File formats follow Google's open
//! source agent (github.com/GoogleCloudPlatform/sapagent). Not certified by SAP.
//!
//! Every file is a snapshot of its own; its id is the "external backup id".

use crate::backup::{backup, BackupOptions, Extra};
use crate::config::Config;
use crate::model::Snapshot;
use crate::repo::Repo;
use crate::{maintenance, open_repo};
use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use futures::StreamExt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tracing::error;

/// Jobs with this prefix belong to HANA's backup catalog; retention policies skip them.
pub const JOB_PREFIX: &str = "backint:";

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq)]
pub enum Function {
    Backup,
    Restore,
    Inquire,
    Delete,
}

/// The arguments SAP HANA passes.
#[derive(Parser, Debug)]
#[command(name = "hdbbackint", version, about = "Backint interface for SAP HANA (experimental)")]
pub struct BackintArgs {
    #[arg(short = 'f')]
    pub function: Function,
    /// User id: identifies the database, e.g. HDB
    #[arg(short = 'u')]
    pub user: String,
    /// The cbr config file, which needs a [backint] section
    #[arg(short = 'p')]
    pub params: Option<PathBuf>,
    #[arg(short = 'i')]
    pub input: Option<PathBuf>,
    #[arg(short = 'o')]
    pub output: Option<PathBuf>,
    /// Accepted but not used: backup id, number of objects, level
    #[arg(short = 's')]
    pub backup_id: Option<String>,
    #[arg(short = 'c')]
    pub count: Option<u64>,
    #[arg(short = 'l')]
    pub level: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Request {
    Software(String),
    /// #PIPE or #FILE
    Save(String),
    Null(Vec<String>),
    Id(Vec<String>),
}

/// Split at spaces outside double quotes. Keeps the quotes.
fn split(line: &str) -> Vec<String> {
    let (mut out, mut word) = (Vec::new(), String::new());
    let (mut quoted, mut escaped) = (false, false);
    for c in line.trim().chars() {
        match c {
            '"' if !escaped => quoted = !quoted,
            ' ' if !quoted => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                continue;
            }
            _ => {}
        }
        escaped = c == '\\' && !escaped;
        word.push(c);
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

fn unquote(word: &str) -> String {
    let inner = word.strip_prefix('"').and_then(|w| w.strip_suffix('"')).unwrap_or(word);
    inner.replace("\\\"", "\"")
}

fn parse(input: &str) -> Result<Vec<Request>> {
    let mut out = Vec::new();
    for line in input.lines() {
        let mut words = split(line).into_iter();
        let Some(key) = words.next() else { continue };
        let rest: Vec<String> = words.collect();
        let first = || rest.first().cloned().with_context(|| format!("incomplete line: {line}"));
        out.push(match key.as_str() {
            "#SOFTWAREID" => Request::Software(first()?),
            "#PIPE" | "#FILE" => Request::Save(first()?),
            "#NULL" => Request::Null(rest),
            "#EBID" => {
                first()?;
                Request::Id(rest)
            }
            _ => continue, // comments
        });
    }
    Ok(out)
}

/// Handle one call. `Ok(false)` when a part of it failed; the output has the details.
pub async fn run(args: &BackintArgs) -> Result<bool> {
    let mut text = String::new();
    match &args.input {
        Some(p) => text = std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?,
        None => {
            std::io::stdin().read_to_string(&mut text)?;
        }
    }
    let requests = parse(&text)?;
    let path = args.params.clone().unwrap_or_else(Config::default_path);
    let config = Config::load(&path)?;
    let name = &config.backint.as_ref().with_context(|| format!("{} has no [backint] section", path.display()))?.repository;
    let repo = open_repo(&config, name, false).await?;
    let (lines, ok) = answer(&repo, args.function, &format!("{JOB_PREFIX}{}", args.user), &requests).await?;
    match &args.output {
        Some(p) => std::fs::write(p, lines).with_context(|| format!("writing {}", p.display()))?,
        None => std::io::stdout().write_all(lines.as_bytes())?,
    }
    Ok(ok)
}

async fn answer(repo: &Repo, function: Function, job: &str, requests: &[Request]) -> Result<(String, bool)> {
    let mut out = String::new();
    let mut ok = true;
    let mut with_time = false;
    for r in requests {
        if let Request::Software(version) = r {
            out += &format!("#SOFTWAREID {version} \"cbr {}\"\n", env!("CARGO_PKG_VERSION"));
            with_time = unquote(version).trim_start_matches("backint ").trim() >= "1.50";
        }
    }
    if function == Function::Backup {
        // HANA may fill several pipes at the same time: serve all of them together.
        let work = requests.iter().filter_map(|r| match r {
            Request::Save(file) => Some(save(repo, job, file)),
            _ => None,
        });
        for (line, saved) in futures::future::join_all(work).await {
            out += &line;
            ok &= saved;
        }
        return Ok((out, ok));
    }

    // Newest first.
    let mut stored: Vec<Snapshot> = repo.list_snapshots().await?.into_iter().filter(|s| s.job == job).collect();
    stored.reverse();
    let matches = |s: &Snapshot, file: Option<&String>| file.is_none_or(|f| s.paths.first() == Some(&unquote(f)));
    match function {
        Function::Restore => {
            let mut work = Vec::new();
            for r in requests {
                let (id, file, target) = match r {
                    Request::Null(w) => (None, w.first(), w.get(1)),
                    Request::Id(w) => (Some(unquote(&w[0])), w.get(1), w.get(2)),
                    _ => continue,
                };
                let file = file.context("restore without a file name")?;
                let found = stored.iter().find(|s| id.as_ref().is_none_or(|id| *id == s.id) && matches(s, Some(file)));
                work.push(fetch(repo, found, file, target.unwrap_or(file)));
            }
            for (line, restored) in futures::future::join_all(work).await {
                out += &line;
                ok &= restored;
            }
        }
        Function::Inquire => {
            for r in requests {
                let (id, file) = match r {
                    Request::Null(w) => (None, w.first()),
                    Request::Id(w) => (Some(unquote(&w[0])), w.get(1)),
                    _ => continue,
                };
                let before = out.len();
                for s in stored.iter().filter(|s| id.as_ref().is_none_or(|id| *id == s.id) && matches(s, file)) {
                    let name = file.cloned().unwrap_or_else(|| format!("\"{}\"", s.paths.first().map_or("", String::as_str).replace('"', "\\\"")));
                    out += &format!("#BACKUP \"{}\" {name}", s.id);
                    if with_time {
                        out += &format!(" \"{}\"", s.time.format("%Y-%m-%dT%H:%M:%S%.3fZ"));
                    }
                    out.push('\n');
                }
                if out.len() == before {
                    out += "#NOTFOUND";
                    if let Some(id) = &id {
                        out += &format!(" \"{id}\"");
                    }
                    if let Some(f) = file {
                        out += &format!(" {f}");
                    }
                    out.push('\n');
                }
            }
        }
        Function::Delete => {
            for r in requests {
                let Request::Id(w) = r else { continue };
                let (id, file) = (unquote(&w[0]), w.get(1));
                let name = file.map(|f| format!(" {f}")).unwrap_or_default();
                let state = match stored.iter().find(|s| s.id == id && matches(s, file)) {
                    None => "#NOTFOUND",
                    Some(s) => match maintenance::forget_ids(repo, std::slice::from_ref(&s.id)).await {
                        Ok(()) => "#DELETED",
                        Err(e) => {
                            error!("deleting {id}: {e:#}");
                            ok = false;
                            "#ERROR"
                        }
                    },
                };
                out += &format!("{state} \"{id}\"{name}\n");
            }
        }
        Function::Backup => unreachable!("handled above"),
    }
    Ok((out, ok))
}

async fn save(repo: &Repo, job: &str, file: &str) -> (String, bool) {
    let from = unquote(file);
    let options = BackupOptions {
        job: job.into(),
        extras: vec![Extra::Stream { path: format!("hana/{}", from.trim_start_matches('/')), from: from.into() }],
        ..Default::default()
    };
    match backup(repo, &options).await {
        Ok(s) => (format!("#SAVED \"{}\" {file} {}\n", s.id, s.stats.total_bytes), true),
        Err(e) => {
            error!("saving {file}: {e:#}");
            (format!("#ERROR {file}\n"), false)
        }
    }
}

async fn fetch(repo: &Repo, snapshot: Option<&Snapshot>, file: &str, target: &str) -> (String, bool) {
    let Some(s) = snapshot else { return (format!("#NOTFOUND {file}\n"), true) };
    match write_to(repo, s, Path::new(&unquote(target))).await {
        Ok(()) => (format!("#RESTORED \"{}\" {file}\n", s.id), true),
        Err(e) => {
            error!("restoring {file}: {e:#}");
            (format!("#ERROR {file}\n"), false)
        }
    }
}

/// Write the content to a pipe that HANA reads, or to a file.
async fn write_to(repo: &Repo, snapshot: &Snapshot, target: &Path) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let tree = repo.load_tree(&snapshot.id).await?;
    let [node] = tree.nodes.as_slice() else { bail!("snapshot {} is not a Backint backup", snapshot.short_id()) };
    let mut out = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(target)
        .await
        .with_context(|| format!("opening {}", target.display()))?;
    let mut chunks = futures::stream::iter(&node.chunks).map(|id| repo.get_chunk(id)).buffered(4);
    while let Some(data) = chunks.next().await {
        out.write_all(&data?).await?;
    }
    out.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_input_files() {
        let input = "#SOFTWAREID \"backint 1.50\" \"HANA HDB server 2.00\"\n#PIPE \"/a b/x_databackup_0_1\" 1024\n#FILE /etc/y\n# comment\n#EBID \"12\" \"/f\" \"/g\"\n#NULL\n";
        assert_eq!(
            parse(input).unwrap(),
            [
                Request::Software("\"backint 1.50\"".into()),
                Request::Save("\"/a b/x_databackup_0_1\"".into()),
                Request::Save("/etc/y".into()),
                Request::Id(vec!["\"12\"".into(), "\"/f\"".into(), "\"/g\"".into()]),
                Request::Null(vec![]),
            ]
        );
        assert!(parse("#PIPE\n").is_err());
        assert_eq!(unquote("\"a\\\"b\""), "a\"b");
    }
}

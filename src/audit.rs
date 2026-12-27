//! Who did what: one line for every sign-in and every change made from the dashboard or with
//! `cbr user`. Each line carries a checksum of the one before it, so edits in the middle show.

use crate::config::Config;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

/// What the first line refers to.
const START: &str = "start";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub time: DateTime<Utc>,
    pub who: String,
    /// Address of the browser, or "this computer" for a command.
    pub from: String,
    pub action: String,
    /// What it was done to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    pub ok: bool,
    /// Checksum of the line before.
    #[serde(default)]
    pub previous: String,
}

impl Entry {
    pub fn new(who: &str, from: &str, action: &str, target: &str, ok: bool) -> Entry {
        // One line each, of a sane length, whatever a browser sends.
        let clean = |s: &str| s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(300).collect::<String>();
        Entry { time: Utc::now(), who: clean(who), from: clean(from), action: clean(action), target: clean(target), ok, previous: String::new() }
    }
}

pub fn path(config: &Config) -> PathBuf {
    config.general.state_dir.join("audit.jsonl")
}

fn checksum(line: &[u8]) -> String {
    blake3::hash(line).to_hex()[..32].to_string()
}

/// The last line without its end, or None in an empty file.
fn last_line(file: &mut File) -> std::io::Result<Option<Vec<u8>>> {
    let len = file.seek(SeekFrom::End(0))?;
    let mut size = 4096;
    loop {
        let start = len.saturating_sub(size);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        if tail.last() == Some(&b'\n') {
            tail.pop();
        }
        if let Some(i) = tail.iter().rposition(|b| *b == b'\n') {
            return Ok(Some(tail.split_off(i + 1)));
        }
        if start == 0 {
            return Ok((!tail.is_empty()).then_some(tail));
        }
        size *= 4;
    }
}

/// Add a line. The daemon and commands may do this at the same time.
pub fn write(config: &Config, mut entry: Entry) -> Result<()> {
    let path = path(config);
    std::fs::create_dir_all(&config.general.state_dir)?;
    let mut o = File::options();
    o.read(true).append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut file = o.open(&path).with_context(|| format!("opening {}", path.display()))?;
    file.lock()?;
    entry.previous = last_line(&mut file)?.map_or(START.into(), |l| checksum(&l));
    let mut line = serde_json::to_vec(&entry)?;
    line.push(b'\n');
    // A line cut short by a crash or a full disk must not swallow this one.
    let len = file.seek(SeekFrom::End(0))?;
    if len > 0 {
        file.seek(SeekFrom::Start(len - 1))?;
        let mut end = [0];
        file.read_exact(&mut end)?;
        if end[0] != b'\n' {
            line.insert(0, b'\n');
        }
    }
    // Not forced to the disk: whoever waits for an answer would wait for a busy disk too.
    file.write_all(&line)?;
    Ok(())
}

/// Like `write`; a full disk must not stop the work itself.
pub fn note(config: &Config, entry: Entry) {
    if let Err(e) = write(config, entry) {
        tracing::error!("the audit log could not be written: {e:#}");
    }
}

/// The newest entries first.
pub fn read(config: &Config, limit: usize) -> Result<Vec<Entry>> {
    let file = match File::open(path(config)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("reading the audit log"),
    };
    let mut kept = std::collections::VecDeque::new();
    for line in BufReader::new(file).split(b'\n') {
        if let Ok(entry) = serde_json::from_slice(&line?) {
            kept.push_front(entry);
            kept.truncate(limit);
        }
    }
    Ok(kept.into())
}

/// Check that no line was changed, removed or added in the middle. Returns how many there are and
/// the checksum of the last one: only a copy of that, kept elsewhere, shows that the end is there.
pub fn verify(config: &Config) -> Result<(usize, String)> {
    let file = match File::open(path(config)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, START.into())),
        Err(e) => return Err(e).context("reading the audit log"),
    };
    let (mut expected, mut count) = (START.to_string(), 0);
    for (i, line) in BufReader::new(file).split(b'\n').enumerate() {
        let line = line?;
        let entry: Entry = serde_json::from_slice(&line).with_context(|| format!("line {} of the audit log is damaged", i + 1))?;
        if entry.previous != expected {
            bail!("the audit log was changed: line {} does not follow the line before it", i + 1);
        }
        expected = checksum(&line);
        count += 1;
    }
    Ok((count, expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_line_shows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.general.state_dir = tmp.path().join("state");
        assert_eq!(verify(&c).unwrap().0, 0);
        std::thread::scope(|s| {
            for t in 0..4 {
                let c = &c;
                s.spawn(move || (0..10).for_each(|i| write(c, Entry::new("me\nyou", "here", "run", &format!("{t} {i} {}", "x".repeat(400 * i)), true)).unwrap()));
            }
        });
        let (count, last) = verify(&c).unwrap();
        assert_eq!(count, 40);
        assert_eq!(read(&c, 3).unwrap().len(), 3);
        assert_eq!(read(&c, 1).unwrap()[0].who, "me you");
        let text = std::fs::read_to_string(path(&c)).unwrap();
        std::fs::write(path(&c), text.replacen("\"here\"", "\"there\"", 1)).unwrap();
        assert!(verify(&c).is_err());
        let without: Vec<_> = text.lines().enumerate().filter(|(i, _)| *i != 5).map(|(_, l)| format!("{l}\n")).collect();
        std::fs::write(path(&c), without.concat()).unwrap();
        assert!(verify(&c).is_err());
        // Lines missing at the end can only be seen by comparing the checksum.
        std::fs::write(path(&c), text.lines().take(39).map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        assert_ne!(verify(&c).unwrap(), (40, last));
        // After a write that was cut short, the next line is still readable.
        std::fs::write(path(&c), "{\"time\":\"20").unwrap();
        write(&c, Entry::new("me", "here", "run", "", true)).unwrap();
        assert_eq!(read(&c, 9).unwrap().len(), 1);
    }
}

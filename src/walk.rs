//! Goes through a folder. Unlike other walkers it opens a folder only when asked to: opening one where
//! a share is mounted waits forever if the server of that share is gone.

use std::fs::{DirEntry, FileType, Metadata};
use std::io;
use std::path::{Path, PathBuf};

/// Folders open at once. Of deeper ones the names are read in one go.
const OPEN: usize = 32;

type Names = Box<dyn Iterator<Item = io::Result<DirEntry>>>;

pub struct Walk {
    root: Option<PathBuf>,
    open: Vec<(PathBuf, Names, Option<u64>)>,
}

pub struct Found {
    pub path: PathBuf,
    pub kind: FileType,
    /// It is where the walk began.
    pub is_root: bool,
    /// Device of the folder around it, when that was opened.
    pub device: Option<u64>,
    entry: Option<DirEntry>,
}

impl Found {
    /// Of a link itself, not of what it points to.
    pub fn metadata(&self) -> io::Result<Metadata> {
        match &self.entry {
            // Windows has it already, also of files that nobody may open.
            Some(e) => e.metadata(),
            None => std::fs::symlink_metadata(&self.path),
        }
    }

    pub fn is_dir(&self) -> bool {
        self.kind.is_dir() || (self.is_root && self.kind.is_symlink() && self.path.is_dir())
    }
}

impl Walk {
    pub fn new(root: &Path) -> Walk {
        Walk { root: Some(root.to_path_buf()), open: Vec::new() }
    }

    /// Continue with what is in this folder.
    pub fn enter(&mut self, dir: &Path) -> io::Result<()> {
        let names = std::fs::read_dir(dir)?;
        let names: Names = if self.open.len() < OPEN { Box::new(names) } else { Box::new(names.collect::<Vec<_>>().into_iter()) };
        self.open.push((dir.to_path_buf(), names, crate::backup::device_of(dir)));
        Ok(())
    }
}

impl Iterator for Walk {
    /// Or the place where something went wrong, and the device of the folder around it.
    type Item = Result<Found, (PathBuf, io::Error, Option<u64>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(path) = self.root.take() {
            return Some(match std::fs::symlink_metadata(&path) {
                Ok(md) => Ok(Found { kind: md.file_type(), path, is_root: true, device: None, entry: None }),
                Err(e) => Err((path, e, None)),
            });
        }
        loop {
            let (dir, names, device) = self.open.last_mut()?;
            match names.next() {
                None => {
                    self.open.pop();
                }
                Some(Err(e)) => return Some(Err((dir.clone(), e, *device))),
                Some(Ok(entry)) => {
                    let path = entry.path();
                    return Some(match entry.file_type() {
                        Ok(kind) => Ok(Found { path, kind, is_root: false, device: *device, entry: Some(entry) }),
                        Err(e) => Err((path, e, *device)),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_everything_but_enters_only_when_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let mut deep = tmp.path().to_path_buf();
        for _ in 0..OPEN + 5 {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("file"), "x").unwrap();
        std::fs::create_dir(tmp.path().join("closed")).unwrap();
        std::fs::write(tmp.path().join("closed/file"), "x").unwrap();
        let (mut walk, mut found) = (Walk::new(tmp.path()), Vec::new());
        while let Some(one) = walk.next() {
            let one = one.unwrap();
            if one.is_dir() && !one.path.ends_with("closed") {
                walk.enter(&one.path).unwrap();
            }
            found.push(one.path);
        }
        assert_eq!(found.len(), 1 + OPEN + 5 + 2);
        assert_eq!(found[0], tmp.path());
        assert!(found.contains(&deep.join("file")) && found.contains(&tmp.path().join("closed")));
    }
}

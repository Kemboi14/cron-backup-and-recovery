//! Browse and search the file listing of a snapshot, one folder at a time.

use crate::model::{Node, NodeKind, Tree};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub kind: NodeKind,
    /// For folders: the size of all files below.
    pub size: u64,
    /// For folders: the number of files below.
    pub files: u64,
    /// Seconds since 1970; `None` for parent folders that are not in the snapshot themselves.
    pub mtime: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// Number of entries before the limit was applied.
    pub total: usize,
}

fn entry(name: &str, node: &Node) -> Entry {
    Entry {
        name: name.to_string(),
        path: node.path.clone(),
        kind: node.kind,
        size: node.size,
        files: u64::from(node.kind == NodeKind::File),
        mtime: Some(node.mtime),
    }
}

/// Contents of folder `dir` (empty = top level): folders first, then by name.
pub fn list(tree: &Tree, dir: &str, limit: usize) -> Listing {
    let dir = dir.trim_matches('/');
    let mut found: BTreeMap<&str, Entry> = BTreeMap::new();
    for node in &tree.nodes {
        let rest = if dir.is_empty() {
            node.path.as_str()
        } else {
            match node.path.strip_prefix(dir).and_then(|r| r.strip_prefix('/')) {
                Some(r) => r,
                None => continue,
            }
        };
        match rest.split_once('/') {
            None if rest.is_empty() => {}
            None => {
                let new = entry(rest, node);
                found
                    .entry(rest)
                    .and_modify(|e| {
                        e.mtime = new.mtime;
                        e.kind = new.kind;
                    })
                    .or_insert(new);
            }
            Some((name, _)) => {
                let e = found.entry(name).or_insert_with(|| Entry {
                    name: name.to_string(),
                    path: node.path[..node.path.len() - rest.len() + name.len()].to_string(),
                    kind: NodeKind::Dir,
                    size: 0,
                    files: 0,
                    mtime: None,
                });
                if node.kind == NodeKind::File {
                    e.size += node.size;
                    e.files += 1;
                }
            }
        }
    }
    let mut entries: Vec<Entry> = found.into_values().collect();
    entries.sort_by_key(|e| e.kind != NodeKind::Dir); // stable: names stay sorted
    let total = entries.len();
    entries.truncate(limit);
    Listing { entries, total }
}

/// Entries whose name contains `query`, ignoring case. A query with a `/` matches the path.
pub fn search(tree: &Tree, query: &str, limit: usize) -> Listing {
    let query = query.to_lowercase();
    let mut entries = Vec::new();
    let mut total = 0;
    for node in &tree.nodes {
        let name = node.path.rsplit('/').next().unwrap_or(&node.path);
        let hay = if query.contains('/') { format!("/{}", node.path) } else { name.to_string() };
        if hay.to_lowercase().contains(&query) {
            total += 1;
            if entries.len() < limit {
                entries.push(entry(name, node));
            }
        }
    }
    Listing { entries, total }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Tree {
        let node = |path: &str, kind, size| Node {
            path: path.into(),
            kind,
            size,
            mode: 0,
            mtime: 5,
            mtime_nsec: 0,
            uid: None,
            gid: None,
            ctime_ns: None,
            chunks: vec![],
            chunk_sizes: vec![],
            link_target: None,
            raw_path: None,
            raw_link: None,
            same_file: None,
            placeholder: false,
            xattrs: Default::default(),
        };
        Tree {
            nodes: vec![
                node("home/al", NodeKind::Dir, 0),
                node("home/al/a.txt", NodeKind::File, 3),
                node("home/al/docs", NodeKind::Dir, 0),
                node("home/al/docs/Report.pdf", NodeKind::File, 10),
                node("home/al2/x", NodeKind::File, 1),
            ],
        }
    }

    #[test]
    fn lists_folders() {
        let root = list(&tree(), "", 10);
        assert_eq!(root.entries.len(), 1);
        let home = &root.entries[0];
        assert_eq!((home.path.as_str(), home.size, home.files, home.mtime), ("home", 14, 3, None));

        let al = list(&tree(), "/home/al/", 10);
        let names: Vec<_> = al.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["docs", "a.txt"], "folders first, no neighbours like al2");
        assert_eq!((al.entries[0].size, al.entries[0].mtime), (10, Some(5)));

        let cut = list(&tree(), "home/al", 1);
        assert_eq!((cut.entries.len(), cut.total), (1, 2));
        assert_eq!(list(&tree(), "nope", 10).total, 0);
    }

    #[test]
    fn searches_names_and_paths() {
        assert_eq!(search(&tree(), "report", 10).entries[0].path, "home/al/docs/Report.pdf");
        assert_eq!(search(&tree(), "home", 10).total, 0, "names only");
        assert_eq!(search(&tree(), "/docs/", 10).total, 1);
    }
}

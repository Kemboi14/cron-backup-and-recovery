//! Snapshot and tree data structures stored in the repository.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A restore point.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Snapshot {
    pub id: String,
    pub time: DateTime<Utc>,
    pub hostname: String,
    pub job: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub parent: Option<String>,
    pub stats: SnapshotStats,
    /// Why this looks like the work of ransomware. Older snapshots are kept while it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alarm: Option<String>,
}

impl Snapshot {
    pub fn short_id(&self) -> &str {
        &self.id[..8.min(self.id.len())]
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SnapshotStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    /// Logical size of all files in the snapshot.
    pub total_bytes: u64,
    /// Files reused unchanged from the parent snapshot (not re-read).
    pub unchanged_files: u64,
    /// Chunks that had to be uploaded.
    pub new_chunks: u64,
    /// Raw size of the uploaded chunks.
    pub new_bytes: u64,
    /// Size of the uploaded chunks after compression + encryption.
    pub stored_bytes: u64,
    /// Files that could not be read.
    pub errors: u64,
    pub duration_secs: f64,
}

/// The file listing of a snapshot.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Tree {
    pub nodes: Vec<Node>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    File,
    Dir,
    Symlink,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Node {
    /// Absolute source path without the leading '/', e.g. `home/alice/doc.txt`.
    pub path: String,
    pub kind: NodeKind,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mode: u32,
    #[serde(default)]
    pub mtime: i64,
    #[serde(default)]
    pub mtime_nsec: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// Inode change time in nanoseconds. Catches edits that keep size and mtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctime_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<String>,
    /// Length of each chunk, for disk images: lets them be read at any place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunk_sizes: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    /// Exact bytes of `path` in hex, if they are not valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_path: Option<String>,
    /// The same for `link_target`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_link: Option<String>,
    /// Files with the same value are one file with several names (hard links).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_file: Option<Box<str>>,
    /// A folder where something was mounted that is not in the backup. Its metadata is made up.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub placeholder: bool,
    /// Extended attributes and ACLs, values in hex.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub xattrs: BTreeMap<String, String>,
}

impl Node {
    /// Whether two file nodes describe the same content according to metadata.
    pub fn same_metadata(&self, other: &Node) -> bool {
        self.kind == other.kind
            && self.size == other.size
            && self.mtime == other.mtime
            && self.mtime_nsec == other.mtime_nsec
            // Snapshots from older versions have no ctime.
            && match (self.ctime_ns, other.ctime_ns) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

//! File names that are not valid UTF-8, and extended attributes (including POSIX ACLs).

use crate::model::Node;
#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
#[cfg(unix)]
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// A readable, unique form of `name`, plus its exact bytes in hex if they are not UTF-8.
/// Invalid bytes become `\xNN`, so that two different names never look the same.
pub fn encode_name(name: &OsStr) -> (String, Option<String>) {
    if let Some(s) = name.to_str() {
        return (s.to_string(), None);
    }
    let bytes = name.as_encoded_bytes();
    let mut out = String::with_capacity(bytes.len() + 8);
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02X}"));
        }
    }
    (out, Some(hex::encode(bytes)))
}

/// Reverse of [`encode_name`].
pub fn decode_name(text: &str, raw: Option<&str>) -> Result<OsString> {
    #[cfg(unix)]
    if let Some(raw) = raw {
        use std::os::unix::ffi::OsStringExt;
        return Ok(OsString::from_vec(hex::decode(raw).context("invalid raw file name")?));
    }
    #[cfg(not(unix))]
    let _ = raw;
    Ok(OsString::from(text))
}

/// Attributes worth keeping, such as tags of the Finder. Others only mean something to the system
/// that set them, and often cannot be set by anyone else.
#[cfg(target_os = "macos")]
fn is_wanted(name: &str) -> bool {
    let of_the_system = ["com.apple.provenance", "com.apple.macl", "com.apple.rootless", "com.apple.quarantine", "com.apple.lastuseddate#PS"];
    !of_the_system.contains(&name) && !name.starts_with("com.apple.system.") && !is_of_linux(name)
}

/// Linux knows these; elsewhere they cannot be set.
#[cfg(target_os = "macos")]
fn is_of_linux(name: &str) -> bool {
    ["trusted.", "security.", "system."].iter().any(|p| name.starts_with(p))
}

/// Says what programs may do with a file, on systems with SELinux.
#[cfg(unix)]
const LABEL: &str = "security.selinux";

/// Attributes worth keeping.
#[cfg(all(unix, not(target_os = "macos")))]
fn is_wanted(name: &str) -> bool {
    name.starts_with("user.")
        || name.starts_with("trusted.")
        || matches!(
            name,
            "security.capability" | LABEL | "system.posix_acl_access" | "system.posix_acl_default"
        )
}

/// Extended attributes of a file (never following symlinks), values in hex.
#[cfg(unix)]
pub fn read_xattrs(path: &Path) -> BTreeMap<String, String> {
    let Ok(names) = xattr::list(path) else {
        return BTreeMap::new(); // not supported here
    };
    names
        .filter_map(|n| n.into_string().ok())
        .filter(|n| is_wanted(n))
        .filter_map(|n| {
            let value = xattr::get(path, &n).ok().flatten()?;
            Some((n, hex::encode(value)))
        })
        .collect()
}

#[cfg(windows)]
pub use crate::windows::read_attributes as read_xattrs;

/// Set the recorded attributes; returns how many could not be set.
#[cfg(unix)]
pub fn write_xattrs(path: &Path, node: &Node) -> u64 {
    let mut failed = 0;
    // Windows permissions mean nothing here.
    // The same goes for what another kind of Unix cannot store.
    for (name, value) in node.xattrs.iter().filter(|(n, _)| !n.starts_with("windows.") && is_wanted(n)) {
        let res = hex::decode(value)
            .map_err(anyhow::Error::from)
            .and_then(|v| Ok(xattr::set(path, name, &v)?));
        if let Err(e) = res {
            tracing::debug!("{}: cannot set {name}: {e}", path.display());
            // The label of another system may mean nothing here, and `restorecon` sets it anyway.
            failed += u64::from(name != LABEL);
        }
    }
    failed
}

#[cfg(windows)]
pub fn write_xattrs(path: &Path, node: &Node) -> u64 {
    crate::windows::write_attributes(path, &node.xattrs)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn names_round_trip() {
        for raw in [&b"plain"[..], b"caf\xe9.txt", b"caf\xe8.txt", b"\xff\xfe"] {
            let name = OsStr::from_bytes(raw);
            let (text, hex) = encode_name(name);
            assert_eq!(decode_name(&text, hex.as_deref()).unwrap(), name);
        }
        assert_eq!(encode_name(OsStr::from_bytes(b"caf\xe9")).0, "caf\\xE9");
        assert_eq!(encode_name(OsStr::new("é")), ("é".to_string(), None));
    }
}

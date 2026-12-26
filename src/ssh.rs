//! Closes the background `ssh` processes behind the SFTP backend.
//!
//! The SSH library starts a master process per connection that goes to the background and
//! never ends on its own. It places their control sockets in `$XDG_STATE_HOME`. We point
//! that to a private directory per cbr process, so that we can find and stop our own.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const PREFIX: &str = "cbr-ssh-";
const STATE_VAR: &str = "XDG_STATE_HOME";

struct Private {
    dir: PathBuf,
    original: Option<OsString>,
}

static PRIVATE: OnceLock<Private> = OnceLock::new();

/// Call once, before any thread is started and only if an SFTP repository may be used.
pub fn prepare() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::temp_dir(); // short, as socket paths are limited to ~100 bytes
        remove_stale(&base);
        let dir = base.join(format!("{PREFIX}{}", std::process::id()));
        // Fails if it exists, so nobody else can prepare the directory for us.
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            tracing::warn!("cannot create {}: {e}; ssh connections may stay open", dir.display());
            return;
        }
        let original = std::env::var_os(STATE_VAR);
        std::env::set_var(STATE_VAR, &dir);
        let _ = PRIVATE.set(Private { dir, original });
    }
}

/// The user's own `$XDG_STATE_HOME`.
pub fn original_state_home() -> Option<OsString> {
    match PRIVATE.get() {
        Some(p) => p.original.clone(),
        None => std::env::var_os(STATE_VAR),
    }
}

/// Give a child process the environment cbr was started with.
pub fn restore_env(command: &mut tokio::process::Command) {
    if let Some(p) = PRIVATE.get() {
        match &p.original {
            Some(v) => command.env(STATE_VAR, v),
            None => command.env_remove(STATE_VAR),
        };
    }
}

/// Close all connections of this process.
pub fn close_all() {
    if let Some(p) = PRIVATE.get() {
        close_dir(&p.dir);
    }
}

fn close_dir(dir: &Path) {
    // Move it away first: an ssh that is just starting then cannot create its socket and
    // gives up, instead of appearing after we have looked.
    let mut closing = dir.as_os_str().to_owned();
    closing.push(".closing");
    let closing = PathBuf::from(closing);
    let dir = match std::fs::rename(dir, &closing) {
        Ok(()) => closing.as_path(),
        Err(_) => dir,
    };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let children: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path().join("master"))
        .filter(|socket| socket.exists())
        .filter_map(|socket| {
            Command::new("ssh")
                .arg("-S")
                .arg(socket)
                .args(["-O", "exit", "cbr"]) // the host name is required but not used
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        })
        .collect();
    for mut c in children {
        let _ = c.wait();
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Clean up after cbr processes that were killed.
#[cfg(unix)]
fn remove_stale(base: &Path) {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    for entry in std::fs::read_dir(base).into_iter().flatten().filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix(PREFIX)?.trim_end_matches(".closing").parse().ok()) else {
            continue;
        };
        let ours = std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_dir() && m.uid() == me);
        if ours && !crate::repo::process_exists(pid) {
            close_dir(&entry.path());
        }
    }
}

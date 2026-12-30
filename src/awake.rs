//! Keeps the computer from falling asleep while a job runs. Closing a laptop still puts it to sleep.

/// The computer may sleep again once this is dropped.
#[cfg(target_os = "macos")]
pub struct Awake(Option<std::process::Child>);

#[cfg(target_os = "macos")]
pub fn stay_awake() -> Awake {
    use std::process::{Command, Stdio};
    // With `-w` it also ends when cbr is killed. The full path, because cbr may run as root.
    let child = Command::new("/usr/bin/caffeinate")
        .args(["-i", "-w", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(e) = &child {
        tracing::warn!("the Mac may fall asleep during this job: {e}");
    }
    Awake(child.ok())
}

#[cfg(target_os = "macos")]
impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
pub use crate::windows::{stay_awake, Awake};

/// Linux computers that run cbr rarely sleep by themselves, and there is no common way to ask.
#[cfg(not(any(windows, target_os = "macos")))]
pub struct Awake;

#[cfg(not(any(windows, target_os = "macos")))]
pub fn stay_awake() -> Awake {
    Awake
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use std::process::Command;

    /// Whether the system says that this program keeps it awake.
    #[cfg(target_os = "macos")]
    fn held() -> bool {
        let children = Command::new("/usr/bin/pgrep").args(["-P", &std::process::id().to_string(), "caffeinate"]).output().unwrap();
        let children = String::from_utf8_lossy(&children.stdout).into_owned();
        let list = Command::new("/usr/bin/pmset").args(["-g", "assertions"]).output().unwrap();
        let list = String::from_utf8_lossy(&list.stdout).into_owned();
        children.lines().any(|id| list.contains(&format!("pid {id}(caffeinate)")))
    }

    #[cfg(windows)]
    fn held() -> bool {
        let list = Command::new("powercfg").arg("/requests").output().unwrap();
        let me = std::env::current_exe().unwrap();
        String::from_utf8_lossy(&list.stdout).contains(me.file_name().unwrap().to_str().unwrap())
    }

    #[test]
    fn stays_awake_only_during_a_job() {
        // Windows shows this list to administrators only.
        if cfg!(windows) && !Command::new("powercfg").arg("/requests").output().unwrap().status.success() {
            return;
        }
        // Other tests in this program hold it for a moment too.
        let wait_for = |wanted| {
            (0..100).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                held() == wanted
            })
        };
        let awake = super::stay_awake();
        assert!(wait_for(true));
        drop(awake);
        assert!(wait_for(false));
    }
}

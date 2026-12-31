//! cbr on this computer: is it running, and how to get in.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(not(windows))]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

const USUAL: &str = "127.0.0.1:8484";
#[cfg(not(windows))]
const SYSTEM_CONFIG: &str = "/etc/cbr/cbr.toml";
#[cfg(not(any(windows, target_os = "macos")))]
const SYSTEM_CBR: &str = "/usr/bin/cbr";
#[cfg(target_os = "macos")]
const SYSTEM_CBR: &str = "/Library/cbr/cbr";

pub struct State {
    /// "ready", "stopped" (installed), "missing", or "new": running, but nobody can sign in yet.
    pub kind: &'static str,
    pub address: String,
    /// Where to go when it is ready.
    pub link: Option<String>,
}

fn quiet(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // no console window
    c
}

/// The cbr program: next to this one, or where packages and people put it.
fn program() -> Option<PathBuf> {
    let name = if cfg!(windows) { "cbr.exe" } else { "cbr" };
    let beside = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join(name)));
    let path = std::env::var_os("PATH").unwrap_or_default();
    // Menus often start programs without the folder of the user's own programs in PATH.
    let own = std::env::var_os("HOME").filter(|_| cfg!(not(windows))).map(|h| PathBuf::from(h).join(".local/bin"));
    let system = cfg!(target_os = "macos").then(|| PathBuf::from("/Library/cbr"));
    beside.into_iter().chain(std::env::split_paths(&path).chain(own).chain(system).map(|d| d.join(name))).find(|p| p.is_file())
}

/// The link of a cbr whose settings this user can read, with its token.
fn own_link() -> Option<String> {
    let out = quiet(program()?).arg("app-link").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let link = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && link.starts_with("http://")).then_some(link)
}

/// Ask a dashboard whether people sign in with a name. None if no cbr answers.
fn asks_for_name(address: &str) -> Option<bool> {
    let to: SocketAddr = address.parse().ok()?;
    let mut s = TcpStream::connect_timeout(&to, Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(4))).ok()?;
    write!(s, "GET /api/login HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n").ok()?;
    let mut answer = String::new();
    s.take(10_000).read_to_string(&mut answer).ok()?;
    let body = answer.split_once("\r\n\r\n")?.1;
    serde_json::from_str::<serde_json::Value>(body.trim()).ok()?["users"].as_bool()
}

pub fn state() -> State {
    let link = own_link();
    let address = link.as_deref().and_then(|l| l.strip_prefix("http://")?.split('/').next()).unwrap_or(USUAL).to_string();
    let plain = format!("http://{address}/");
    let (kind, link) = match (asks_for_name(&address), link) {
        // People have names here: signing in with the token would hide who it was.
        (Some(true), _) => ("ready", Some(plain)),
        (Some(false), Some(link)) => ("ready", Some(link)),
        (Some(false), None) => ("new", None),
        (None, _) if program().is_some() => ("stopped", None),
        (None, _) => ("missing", None),
    };
    State { kind, address, link }
}

/// The system asks for the password of an administrator.
#[cfg(target_os = "macos")]
fn as_admin(program: &str, args: &[&str], input: &str) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    // Other people on this Mac can see the arguments of programs: what is secret goes through a
    // private file.
    let mut noise = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut noise).map_err(|_| "no random numbers")?;
    let file = std::env::temp_dir().join(format!("cbr-{:032x}", u128::from_ne_bytes(noise)));
    let saved = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file).and_then(|mut f| f.write_all(input.as_bytes()));
    let quoted = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let command = [program].iter().chain(args).map(|a| quoted(a)).collect::<Vec<_>>().join(" ");
    let script = "on run argv\ndo shell script (item 1 of argv) with administrator privileges\nend run";
    let out = saved.and_then(|()| Command::new("/usr/bin/osascript").args(["-e", script, &format!("{command} < {}", quoted(&file.to_string_lossy()))]).output());
    let _ = std::fs::remove_file(&file);
    let out = out.map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    if text.contains("-128") {
        return Err("That was not allowed. The password of an administrator is needed.".into());
    }
    // As in "0:52: execution error: error: that name is taken (1)".
    let text = text.trim().rsplit_once("execution error: ").map_or(text.trim(), |t| t.1);
    Err(text.trim_start_matches("error: ").to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn as_admin(program: &str, args: &[&str], input: &str) -> Result<(), String> {
    let mut child = Command::new("pkexec")
        .arg(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| format!("This needs an administrator. Run in a terminal: sudo {program} {}", args.join(" ")))?;
    // Fails if the program ended before reading; its own message is the better one.
    let _ = child.stdin.take().map(|mut i| i.write_all(input.as_bytes()));
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let text = text.trim().trim_start_matches("error: ");
    Err(if matches!(out.status.code(), Some(126 | 127)) || text.is_empty() { "That was not allowed. The password of an administrator is needed.".into() } else { text.to_string() })
}

/// The first administrator. Older versions of cbr need the name and the role.
const FIRST: [&str; 5] = ["user", "add", "admin", "--role", "admin"];

/// Make the first administrator and sign in. Returns where to go then.
pub fn set_password(password: &str) -> Result<String, String> {
    if password.contains(['\n', '\r']) {
        return Err("Choose another password.".into());
    }
    add_first(password)?;
    let address = state().address;
    // Without the token the page asks for the password once more, which is no reason to fail.
    Ok(sign_in(&address, password).map_or(format!("http://{address}/"), |token| format!("http://{address}/#token={token}")))
}

#[cfg(not(windows))]
fn add_first(password: &str) -> Result<(), String> {
    if !Path::new(SYSTEM_CBR).is_file() {
        return Err("Run in a terminal: cbr user password".into());
    }
    as_admin(SYSTEM_CBR, &[&["-c", SYSTEM_CONFIG][..], &FIRST[..]].concat(), &format!("{password}\n"))
}

/// Windows asks whether this is allowed. A program started that way gets no input from this one, so
/// the password goes through a file in the private folder of this user.
#[cfg(windows)]
fn add_first(password: &str) -> Result<(), String> {
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from).ok_or(format!("{name} is not set"));
    let cbr = folder("ProgramFiles")?.join("cbr\\cbr.exe");
    let config = folder("ProgramData")?.join("cbr\\cbr.toml");
    if !cbr.is_file() {
        return Err("Run in a terminal: cbr user password".into());
    }
    let mut noise = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut noise).map_err(|_| "no random numbers")?;
    let file = std::env::temp_dir().join(format!("cbr-{:032x}", u128::from_ne_bytes(noise)));
    let saved = std::fs::OpenOptions::new().write(true).create_new(true).open(&file).and_then(|mut f| f.write_all(format!("{password}\r\n").as_bytes()));
    let done = saved.and_then(|()| quiet("powershell.exe").args(["-NoProfile", "-Command", &elevated(&cbr, &config, &file)]).status());
    let _ = std::fs::remove_file(&file);
    match done.map_err(|e| e.to_string())?.code() {
        Some(0) => Ok(()),
        Some(NOT_ALLOWED) => Err("That was not allowed. An administrator is needed.".into()),
        _ => Err("cbr did not accept this password. Choose another one.".into()),
    }
}

#[cfg(windows)]
const NOT_ALLOWED: i32 = 200;

/// PowerShell that runs cbr as administrator with a file as its input, and ends with its result.
#[cfg(windows)]
fn elevated(cbr: &std::path::Path, config: &std::path::Path, input: &std::path::Path) -> String {
    let command = format!("/D /S /C \"\"{}\" -c \"{}\" {} < \"{}\"\"", cbr.display(), config.display(), FIRST.join(" "), input.display());
    let command = command.replace('\'', "''");
    format!("try {{ $p = Start-Process \"$env:SystemRoot\\System32\\cmd.exe\" -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ErrorAction Stop -ArgumentList '{command}' }} catch {{ exit {NOT_ALLOWED} }}; exit $p.ExitCode")
}

/// Sign in on this computer, so that nobody has to enter a password that was just chosen.
fn sign_in(address: &str, password: &str) -> Option<String> {
    let to: SocketAddr = address.parse().ok()?;
    let body = serde_json::json!({ "user": FIRST[2], "password": password, "stay": true }).to_string();
    let mut s = TcpStream::connect_timeout(&to, Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(15))).ok()?;
    write!(s, "POST /api/login HTTP/1.1\r\nHost: {address}\r\nX-CBR: 1\r\nUser-Agent: AppleWebKit/ {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", system(), body.len()).ok()?;
    let mut answer = String::new();
    s.take(10_000).read_to_string(&mut answer).ok()?;
    let token = serde_json::from_str::<serde_json::Value>(answer.split_once("\r\n\r\n")?.1.trim()).ok()?["token"].as_str()?.to_string();
    token.bytes().all(|b| b.is_ascii_hexdigit()).then_some(token)
}

/// As browsers say it, so that the list of devices shows "App on Windows".
fn system() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "Mac OS X",
        _ => "Linux",
    }
}

fn wait_for_it() -> Result<(), String> {
    for _ in 0..40 {
        if !matches!(state().kind, "stopped" | "missing") {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("cbr was started but does not answer. Its log says why.".into())
}

#[cfg(target_os = "macos")]
pub fn start() -> Result<(), String> {
    const SERVICE: &str = "/Library/LaunchDaemons/io.github.kemboi14.cbr.plist";
    if !Path::new(SERVICE).exists() {
        return Err("cbr has no service here. Start it in a terminal with: cbr daemon".into());
    }
    // It may be known already and only have stopped.
    let script = format!("launchctl bootstrap system {SERVICE} 2>/dev/null; launchctl kickstart system/io.github.kemboi14.cbr");
    as_admin("/bin/sh", &["-c", &script], "")?;
    wait_for_it()
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn start() -> Result<(), String> {
    // A service of this user, or the one of the computer.
    let own = |args: &[&str]| quiet("systemctl").arg("--user").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if own(&["cat", "cbr.service"]) {
        own(&["enable", "--now", "cbr.service"]);
    } else if Path::new(SYSTEM_CONFIG).exists() {
        as_admin("systemctl", &["enable", "--now", "cbr.service"], "")?;
    } else {
        return Err("cbr has no service here. Start it in a terminal with: cbr daemon".into());
    }
    wait_for_it()
}

#[cfg(windows)]
pub fn start() -> Result<(), String> {
    let script = "Start-Process schtasks.exe -Verb RunAs -WindowStyle Hidden -Wait -ArgumentList '/Run','/TN','\"Cron Backup and Recovery\"'";
    let done = quiet("powershell.exe").args(["-NoProfile", "-Command", script]).status();
    if !done.is_ok_and(|s| s.success()) {
        return Err("That was not allowed. An administrator is needed.".into());
    }
    wait_for_it()
}

/// For when there is no window to show anything in.
pub fn alarm(text: &str) {
    eprintln!("{text}");
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(window: *const std::ffi::c_void, text: *const u16, title: *const u16, kind: u32) -> i32;
        }
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        // SAFETY: both texts end with a zero and live until the call returns.
        unsafe { MessageBoxW(std::ptr::null(), wide(text).as_ptr(), wide("Backup and Recovery").as_ptr(), 0x10) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dashboard that answers once. Returns its address and what it was asked.
    fn answers(with: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let asked = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let (mut text, mut part) = (String::new(), [0; 1000]);
            while !text.ends_with('}') {
                let n = s.read(&mut part).unwrap();
                text.push_str(std::str::from_utf8(&part[..n]).unwrap());
            }
            write!(s, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{with}").unwrap();
            text
        });
        (address, asked)
    }

    #[test]
    fn signs_in_after_choosing_a_password() {
        let (address, asked) = answers("{\"token\":\"0a1b\"}");
        assert_eq!(sign_in(&address, "pass \"word\" ü").as_deref(), Some("0a1b"));
        let asked = asked.join().unwrap();
        let (head, body) = asked.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("X-CBR: 1") && head.contains(&format!("Content-Length: {}", body.len())), "{head}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(body).unwrap()["password"], "pass \"word\" ü");
        // It becomes part of an address.
        let (address, _asked) = answers("{\"token\":\"1#x\"}");
        assert_eq!(sign_in(&address, "x"), None);
    }

    /// Without -Verb, which would ask the person at the screen.
    #[cfg(windows)]
    #[test]
    fn the_password_reaches_cbr_on_windows() {
        let dir = std::env::temp_dir().join(format!("cbr it's a test {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cbr, config, input, out) = (dir.join("cbr.cmd"), dir.join("cbr.toml"), dir.join("input"), dir.join("out"));
        std::fs::write(&cbr, "@set /p line=\r\n@>\"%~dp0out\" echo %* %line%\r\n@exit 7\r\n").unwrap();
        std::fs::write(&input, "long enough 1\r\n").unwrap();
        let script = elevated(&cbr, &config, &input);
        assert!(script.contains("-Verb RunAs"));
        let done = quiet("powershell.exe").args(["-NoProfile", "-Command", &script.replace("-Verb RunAs", "")]).status().unwrap();
        let said = std::fs::read_to_string(&out).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(done.code(), Some(7));
        assert!(said.contains("cbr.toml\" user add admin --role admin long enough 1"), "{said}");
    }
}

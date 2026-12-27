//! Other computers that this app has opened.

use crate::tunnel::{self, Found};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

pub fn folder() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("cbr-desktop")
}

#[derive(Default, Serialize, Deserialize)]
pub struct Computers {
    pub list: Vec<String>,
    /// The approved certificates of those that made their own.
    #[serde(default)]
    pub approved: BTreeMap<String, String>,
}

impl Computers {
    pub fn load() -> Computers {
        std::fs::read(folder().join("computers.json")).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(folder())?;
            std::fs::write(folder().join("computers.json"), serde_json::to_vec_pretty(self)?)
        };
        write().map_err(|e| format!("The list could not be saved: {e}"))
    }
}

/// `https://host:port` from what someone typed. Without a scheme it is HTTPS.
pub fn tidy(typed: &str) -> Option<String> {
    let typed = typed.trim().trim_end_matches('/');
    let (scheme, host) = typed.split_once("://").unwrap_or(("https", typed));
    let plain = |c: char| c.is_ascii_alphanumeric() || ".-:[]".contains(c);
    let scheme = scheme.to_ascii_lowercase();
    ((scheme == "https" || scheme == "http") && !host.is_empty() && host.chars().all(plain)).then(|| format!("{scheme}://{}", host.to_ascii_lowercase()))
}

fn connects(address: &str) -> bool {
    let (scheme, host) = address.split_once("://").unwrap_or(("https", address));
    let has_port = host.rsplit_once(':').is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let host = if has_port { host.to_string() } else { format!("{host}:{}", if scheme == "http" { 80 } else { 443 }) };
    host.to_socket_addrs().is_ok_and(|mut all| all.any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(4)).is_ok()))
}

pub enum Opened {
    Go(String),
    /// Compare this fingerprint of the address first.
    Compare(String, String),
}

/// Check that something answers there and remember it. `approve` is a fingerprint that the person
/// has just compared.
pub fn open(typed: &str, approve: Option<String>) -> Result<Opened, String> {
    let address = tidy(typed).ok_or("Enter an address such as https://server.example:8485")?;
    let mut all = Computers::load();
    let mut url = format!("{address}/");
    if address.starts_with("http://") {
        if !connects(&address) {
            return Err(format!("Nothing answers at {address}. Is that computer on, and does its dashboard listen on the network?"));
        }
    } else {
        let known = approve.as_ref().or(all.approved.get(&address)).cloned();
        match tunnel::find(&address, known.as_deref())? {
            Found::Trusted => {}
            Found::Door(door) => url = door,
            Found::New(shown) => return Ok(Opened::Compare(address, shown)),
            Found::Changed => {
                return Err(format!("{address} shows another certificate than before. Someone may be in between, so nothing was sent. If cbr was installed again there, choose Remove and add it again."));
            }
        }
        if let Some(f) = approve {
            all.approved.insert(address.clone(), f);
            all.save()?;
        }
    }
    if !all.list.contains(&address) {
        all.list.push(address.clone());
        all.save()?;
    }
    Ok(Opened::Go(url))
}

#[cfg(test)]
mod tests {
    use super::tidy;

    #[test]
    fn addresses() {
        assert_eq!(tidy(" Backup.Example:8484/ ").as_deref(), Some("https://backup.example:8484"));
        assert_eq!(tidy("http://10.0.0.2").as_deref(), Some("http://10.0.0.2"));
        for bad in ["", "file:///etc", "javascript:alert(1)//", "https://a@b", "https://a/b", "ssh://x"] {
            assert_eq!(tidy(bad), None, "{bad}");
        }
    }
}

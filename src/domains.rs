//! Accounts for everyone with a mail address at one of the chosen domains. A code sent to the
//! address shows that it is really theirs: anyone could type any address.

use crate::config::Config;
use crate::crypto::random_bytes;
use crate::users::{self, same};
use anyhow::{bail, Result};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const CODE_MINUTES: u64 = 30;
const TRIES: u32 = 5;
/// For one address within an hour, so that nobody gets flooded with mails.
const CODES_PER_HOUR: usize = 5;
const MAX_ADDRESSES: usize = 1000;

/// Everyone can have an address there, so they do not say who someone is.
const PUBLIC: [&str; 16] = ["gmail.com", "googlemail.com", "outlook.com", "hotmail.com", "live.com", "msn.com", "yahoo.com", "ymail.com",
    "icloud.com", "me.com", "aol.com", "gmx.com", "gmx.de", "web.de", "mail.com", "proton.me"];

/// "@Example.com " is the same as "example.com".
pub fn tidy(domain: &str) -> String {
    domain.trim().trim_start_matches('@').to_lowercase()
}

pub fn check(config: &Config) -> Result<()> {
    check_domains(&config.web.sign_up_domains)?;
    if !config.web.sign_up_domains.is_empty() && config.email.is_none() {
        bail!("sign_up_domains needs [email]: cbr sends a code to each new address");
    }
    if config.web.sign_up_role == Some(users::Role::Admin) {
        bail!("sign_up_role cannot be admin: make administrators yourself");
    }
    Ok(())
}

pub fn check_domains(all: &[String]) -> Result<()> {
    for d in all {
        let domain = tidy(d);
        let part = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !domain.contains('.') || !domain.split('.').all(part) {
            bail!("'{d}' is not a mail domain such as example.com");
        }
        if PUBLIC.contains(&domain.as_str()) {
            bail!("everyone can get an address at {domain}, so it would let everyone in");
        }
    }
    Ok(())
}

/// The address in the form that is saved, if it is at one of the domains.
pub fn address(config: &Config, name: &str) -> Option<String> {
    let name = name.trim().to_lowercase();
    let (person, domain) = name.split_once('@')?;
    let plain = !person.is_empty() && person.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    (plain && config.web.sign_up_domains.iter().any(|d| tidy(d) == domain)).then_some(name)
}

/// The codes on their way. A restart forgets them, and people ask for a new one.
#[derive(Default)]
pub struct Codes(Mutex<HashMap<String, Sent>>);

#[derive(Default)]
struct Sent {
    code: Option<String>,
    tries: u32,
    /// When codes were made for this address, the newest last.
    made: Vec<Instant>,
}

impl Codes {
    /// A new code for this address. The one before stops working.
    pub fn make(&self, address: &str) -> Result<String> {
        let mut all = self.0.lock().unwrap();
        for sent in all.values_mut() {
            sent.made.retain(|t| t.elapsed() < Duration::from_secs(3600));
        }
        all.retain(|_, sent| !sent.made.is_empty());
        if all.len() >= MAX_ADDRESSES {
            bail!("too many people ask for a code. Try again in an hour");
        }
        let sent = all.entry(address.into()).or_default();
        if sent.made.len() >= CODES_PER_HOUR {
            bail!("too many codes for this address. Try again in an hour");
        }
        let code = format!("{:08}", u64::from_le_bytes(random_bytes()) % 100_000_000);
        sent.made.push(Instant::now());
        (sent.code, sent.tries) = (Some(code.clone()), 0);
        Ok(code)
    }

    /// Whether this is the code for the address. It works once, and ends after a few wrong tries.
    pub fn take(&self, address: &str, given: &str) -> bool {
        let given: String = given.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
        let mut all = self.0.lock().unwrap();
        let Some(sent) = all.get_mut(address) else { return false };
        let fresh = sent.made.last().is_some_and(|t| t.elapsed() < Duration::from_secs(CODE_MINUTES * 60));
        let right = fresh && sent.code.as_ref().is_some_and(|c| same(c.as_bytes(), given.as_bytes()));
        sent.tries += 1;
        if right || !fresh || sent.tries >= TRIES {
            sent.code = None;
        }
        right
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(domains: &str, more: &str) -> Result<Config> {
        let c: Config = toml::from_str(&format!(
            "[web]\nsign_up_domains = {domains}\n{more}\n[email]\nserver = \"mail\"\nfrom = \"cbr@example.com\"\nto = [\"me@example.com\"]"
        ))?;
        c.validate()?;
        Ok(c)
    }

    #[test]
    fn only_addresses_at_the_domains() {
        let c = config(r#"["Example.com", "@office.example.org"]"#, "").unwrap();
        assert_eq!(address(&c, " Ann.Lee@EXAMPLE.com ").as_deref(), Some("ann.lee@example.com"));
        assert_eq!(address(&c, "bob@office.example.org").as_deref(), Some("bob@office.example.org"));
        for wrong in ["ann", "@example.com", "ann@example.org", "ann@sub.example.com", "ann@example.com.evil.org", "ann@evil.org@example.com",
            "ann@evilexample.com", "ann@example.com\r\nRCPT TO:<eve@evil.org>", "ann,eve@example.com", "аnn@example.com"] {
            assert_eq!(address(&c, wrong), None, "{wrong}");
        }
        assert_eq!(address(&Config::default(), "ann@example.com"), None);
    }

    #[test]
    fn refuses_settings_that_let_everyone_in() {
        for wrong in [r#"["gmail.com"]"#, r#"["com"]"#, r#"[""]"#, r#"["*.example.com"]"#, r#"["ann@example.com"]"#] {
            assert!(config(wrong, "").is_err(), "{wrong}");
        }
        assert!(config(r#"["example.com"]"#, "sign_up_role = \"admin\"").is_err());
        assert!(config(r#"["example.com"]"#, "sign_up_role = \"operator\"").is_ok());
        let no_mail: Config = toml::from_str("[web]\nsign_up_domains = [\"example.com\"]").unwrap();
        assert!(no_mail.validate().is_err());
    }

    #[test]
    fn a_code_works_once_and_not_after_guessing() {
        let codes = Codes::default();
        let code = codes.make("a@x.org").unwrap();
        assert!(!codes.take("b@x.org", &code));
        assert!(codes.take("a@x.org", &format!(" {} {} ", &code[..4], &code[4..])));
        assert!(!codes.take("a@x.org", &code), "only once");
        let (old, new) = (codes.make("a@x.org").unwrap(), codes.make("a@x.org").unwrap());
        assert!(old == new || !codes.take("a@x.org", &old), "only the newest");
        for _ in 0..TRIES {
            codes.take("a@x.org", "wrong");
        }
        assert!(!codes.take("a@x.org", &new), "after guessing");
        (0..CODES_PER_HOUR - 3).for_each(|_| drop(codes.make("a@x.org").unwrap()));
        assert!(codes.make("a@x.org").is_err(), "no flood of mails");
        assert!(codes.make("b@x.org").is_ok());
    }
}

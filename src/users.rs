//! People who may use the dashboard: passwords, roles and two-step sign-in. Kept in
//! `users.json` in the state folder, apart from the settings. The access token of the `[web]`
//! section always works too, so that nobody can lock everyone out.

use crate::config::Config;
use crate::crypto::{derive_kek, random_bytes};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Each role may also do what the ones before it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// See jobs, results and the names of files in backups
    Viewer,
    /// Also start backups, checks and restore drills
    Operator,
    /// Also restore and download everything that is in the backups
    Restorer,
    /// Everything, also settings and people
    Admin,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Restorer => "restorer",
            Role::Admin => "admin",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Password {
    salt: String,
    hash: String,
    m: u32,
    t: u32,
    p: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TwoStep {
    /// Shared with the app on the phone, base32.
    secret: String,
    /// The 30 seconds of the last code used: each code works once.
    #[serde(default)]
    used: u64,
    /// Checksums of the codes for a lost phone. Each works once.
    #[serde(default)]
    spare: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub role: Role,
    password: Password,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    two_step: Option<TwoStep>,
    pub created: DateTime<Utc>,
    #[serde(default)]
    pub last_seen: Option<DateTime<Utc>>,
    /// Changes with the password. Sign-ins made with another value have ended.
    #[serde(default)]
    pub stamp: String,
}

impl User {
    pub fn has_two_step(&self) -> bool {
        self.two_step.is_some()
    }

    pub fn spare_codes(&self) -> usize {
        self.two_step.as_ref().map_or(0, |t| t.spare.len())
    }
}

pub type Users = BTreeMap<String, User>;

// ---- file ----------------------------------------------------------------

fn path(config: &Config) -> PathBuf {
    config.general.state_dir.join("users.json")
}

pub fn load(config: &Config) -> Result<Users> {
    read(&path(config))
}

/// Empty if there is no such file.
pub(crate) fn read<T: Default + serde::de::DeserializeOwned>(file: &Path) -> Result<T> {
    match std::fs::read(file) {
        Ok(data) => serde_json::from_slice(&data).with_context(|| format!("{} is damaged", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Change the file while nobody else does: the daemon and `cbr user` can run at the same time.
fn change<T>(config: &Config, work: impl FnOnce(&mut Users) -> Result<T>) -> Result<T> {
    let _lock = lock(config)?;
    let mut users = load(config)?;
    let result = work(&mut users)?;
    replace(&path(config), &serde_json::to_vec_pretty(&users)?).context("saving the users")?;
    Ok(result)
}

fn lock(config: &Config) -> Result<File> {
    let dir = &config.general.state_dir;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let lock = File::create(dir.join("users.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Write a private file so that there is always either the old or the new one.
pub(crate) fn replace(file: &Path, data: &[u8]) -> Result<()> {
    let new = file.with_extension("json.new");
    let _ = std::fs::remove_file(&new);
    crate::setup::private_file(&new, data)?;
    // On Windows this fails for a moment while someone reads the file.
    let mut tries = 0;
    while let Err(e) = std::fs::rename(&new, file) {
        tries += 1;
        if tries > 20 {
            return Err(e).with_context(|| format!("replacing {}", file.display()));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn with<T>(config: &Config, name: &str, work: impl FnOnce(&mut User) -> Result<T>) -> Result<T> {
    change(config, |users| work(users.get_mut(name).ok_or_else(|| anyhow!("there is no user '{name}'"))?))
}

// ---- passwords -----------------------------------------------------------

fn hash(password: &str) -> Result<Password> {
    let salt: [u8; 16] = random_bytes();
    let (m, t, p) = (19 * 1024, 2, 1);
    Ok(Password { salt: hex::encode(salt), hash: hex::encode(derive_kek(password, &salt, m, t, p)?), m, t, p })
}

fn matches(saved: &Password, password: &str) -> Result<bool> {
    let given = derive_kek(password, &hex::decode(&saved.salt)?, saved.m, saved.t, saved.p)?;
    Ok(same(&given, &hex::decode(&saved.hash)?))
}

/// Compare without telling by the time it takes how much was right.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn check_name(name: &str) -> Result<()> {
    let plain = |c: char| c.is_alphanumeric() || "._-@".contains(c);
    if name.is_empty() || name.chars().count() > 60 || !name.chars().all(plain) {
        bail!("a user name has 1 to 60 letters, digits or . _ - @");
    }
    Ok(())
}

fn check_password(name: &str, password: &str) -> Result<()> {
    let count = password.chars().count();
    if count < 10 {
        bail!("the password needs at least 10 characters");
    }
    if count > 500 {
        bail!("the password is too long");
    }
    if password.to_lowercase().contains(&name.to_lowercase()) && name.chars().count() > 3 {
        bail!("the password must not contain the user name");
    }
    let first = password.chars().next();
    if password.chars().all(|c| Some(c) == first) {
        bail!("choose a password that is harder to guess");
    }
    Ok(())
}

/// Whether someone could have this name and password.
pub fn fits(name: &str, password: &str) -> Result<()> {
    check_name(name)?;
    check_password(name, password)
}

// ---- people --------------------------------------------------------------

/// The name as it is saved: "Ann@example.com" may sign in as "ann@example.com".
pub fn known_as(config: &Config, name: &str) -> Result<String> {
    let users = load(config)?;
    let saved = users.contains_key(name).then_some(name).or_else(|| users.keys().map(String::as_str).find(|n| n.to_lowercase() == name.to_lowercase()));
    Ok(saved.unwrap_or(name).to_string())
}

/// The name of the first administrator, unless another one is chosen.
pub const FIRST: &str = "admin";

/// The name of the only person, who then needs to give just a password. None if there are more or
/// nobody.
pub fn only(users: &Users) -> Option<&str> {
    let mut names = users.keys();
    names.next().filter(|_| names.next().is_none()).map(String::as_str)
}

pub fn add(config: &Config, name: &str, role: Role, password: &str) -> Result<()> {
    check_name(name)?;
    check_password(name, password)?;
    let password = hash(password)?;
    change(config, |users| insert(users, name, role, password))
}

/// Someone who has just proven to own the mail address `name`.
pub fn add_owner(config: &Config, name: &str, role: Role, password: &str) -> Result<()> {
    fits(name, password)?;
    let password = hash(password)?;
    change(config, |users| {
        insert(users, name, role, password)?;
        entered(users, name);
        Ok(())
    })
}

/// The administrator who comes first. Fails once there is anyone.
pub fn add_first(config: &Config, name: &str, password: &str) -> Result<()> {
    check_name(name)?;
    check_password(name, password)?;
    let password = hash(password)?;
    change(config, |users| {
        if !users.is_empty() {
            bail!("someone has an account already. Sign in, or ask for one");
        }
        insert(users, name, Role::Admin, password)?;
        entered(users, name);
        Ok(())
    })
}

fn insert(users: &mut Users, name: &str, role: Role, password: Password) -> Result<()> {
    // Two names that look the same would make the audit log useless.
    if taken(users, name) {
        bail!("there is already a user '{name}'");
    }
    users.insert(name.into(), User { role, password, two_step: None, created: Utc::now(), last_seen: None, stamp: hex::encode(random_bytes::<8>()) });
    Ok(())
}

/// Making these accounts also signs in.
fn entered(users: &mut Users, name: &str) {
    if let Some(u) = users.get_mut(name) {
        u.last_seen = Some(Utc::now());
    }
}

fn taken<T>(all: &BTreeMap<String, T>, name: &str) -> bool {
    all.keys().any(|n| n.to_lowercase() == name.to_lowercase())
}

// ---- asking for an account -------------------------------------------------

/// Someone who made an account on the sign-in page. It opens nothing until an administrator
/// approves it. Kept in `requests.json`, apart from the users, so that it cannot be mistaken for one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    password: Password,
    pub asked: DateTime<Utc>,
    pub from: String,
}

pub type Requests = BTreeMap<String, Request>;

const REQUEST_DAYS: i64 = 14;
const MAX_REQUESTS: usize = 50;

fn requests_path(config: &Config) -> PathBuf {
    config.general.state_dir.join("requests.json")
}

pub fn requests(config: &Config) -> Result<Requests> {
    let mut all: Requests = read(&requests_path(config))?;
    all.retain(|_, r| Utc::now() - r.asked < chrono::Duration::days(REQUEST_DAYS));
    Ok(all)
}

fn save_requests(config: &Config, all: &Requests) -> Result<()> {
    replace(&requests_path(config), &serde_json::to_vec_pretty(all)?).context("saving the requests for accounts")
}

/// Ask for an account. False if the name is taken: only for the log, as the one who asks must not
/// learn which names exist.
pub fn ask(config: &Config, name: &str, password: &str, from: &str) -> Result<bool> {
    check_name(name)?;
    check_password(name, password)?;
    let password = hash(password)?;
    let _lock = lock(config)?;
    let mut all = requests(config)?;
    if taken(&load(config)?, name) || taken(&all, name) {
        return Ok(false);
    }
    if all.len() >= MAX_REQUESTS {
        bail!("too many people are waiting for an account. Ask an administrator");
    }
    all.insert(name.into(), Request { password, asked: Utc::now(), from: from.into() });
    save_requests(config, &all)?;
    Ok(true)
}

pub fn approve(config: &Config, name: &str, role: Role) -> Result<()> {
    let nobody = || anyhow!("'{name}' is not waiting for an account");
    change(config, |users| insert(users, name, role, requests(config)?.remove(name).ok_or_else(nobody)?.password))?;
    // Only now, so that nobody gets lost if saving the users fails.
    decline(config, name)
}

pub fn decline(config: &Config, name: &str) -> Result<()> {
    let _lock = lock(config)?;
    let mut all = requests(config)?;
    all.remove(name).with_context(|| format!("'{name}' is not waiting for an account"))?;
    save_requests(config, &all)
}

// ---- invitations -----------------------------------------------------------

/// Whoever has the link may make one account with this role. Kept in `invites.json` by the
/// checksum of the code in the link.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invite {
    pub role: Role,
    pub by: String,
    /// `by` is one of the users. The invitation ends when that one is no administrator any more.
    person: bool,
    pub made: DateTime<Utc>,
}

impl Invite {
    pub fn until(&self) -> DateTime<Utc> {
        self.made + chrono::Duration::days(INVITE_DAYS)
    }

    fn valid(&self, users: &Users) -> bool {
        Utc::now() < self.until() && (!self.person || users.get(&self.by).is_some_and(|u| u.role == Role::Admin))
    }
}

pub type Invites = BTreeMap<String, Invite>;

pub const INVITE_DAYS: i64 = 7;
const MAX_INVITES: usize = 100;

fn invites_path(config: &Config) -> PathBuf {
    config.general.state_dir.join("invites.json")
}

/// The ones that still work.
pub fn invites(config: &Config) -> Result<Invites> {
    let users = load(config)?;
    let mut all: Invites = read(&invites_path(config))?;
    all.retain(|_, i| i.valid(&users));
    Ok(all)
}

fn save_invites(config: &Config, all: &Invites) -> Result<()> {
    replace(&invites_path(config), &serde_json::to_vec_pretty(all)?).context("saving the invitations")
}

/// Returns the code for the link.
pub fn invite(config: &Config, role: Role, by: &str, person: bool) -> Result<String> {
    let _lock = lock(config)?;
    let mut all = invites(config)?;
    if all.len() >= MAX_INVITES {
        bail!("there are too many open invitations. Take some back first");
    }
    let code = base32(&random_bytes::<20>());
    all.insert(Sessions::key(&code), Invite { role, by: by.into(), person, made: Utc::now() });
    save_invites(config, &all)?;
    Ok(code)
}

/// Take invitations back whose key starts with `id`. See `Sessions::id`.
pub fn uninvite(config: &Config, id: &str) -> Result<Invite> {
    let _lock = lock(config)?;
    let mut all = invites(config)?;
    let key = all.keys().find(|k| Sessions::id(k) == id).cloned().context("this invitation was used already or has ended")?;
    let gone = all.remove(&key).context("no such invitation")?;
    save_invites(config, &all)?;
    Ok(gone)
}

/// Make the account of someone with an invitation. None if the code is wrong, used or too old.
pub fn join(config: &Config, name: &str, password: &str, code: &str) -> Result<Option<Invite>> {
    let key = Sessions::key(code.trim());
    // First, so that strangers cannot make this computer work hard.
    if !invites(config)?.contains_key(&key) {
        return Ok(None);
    }
    check_name(name)?;
    check_password(name, password)?;
    let password = hash(password)?;
    change(config, |users| {
        let mut all = invites(config)?;
        let Some(invite) = all.remove(&key) else { return Ok(None) };
        insert(users, name, invite.role, password)?;
        entered(users, name);
        // Before the user is saved: better a lost invitation than one that works twice.
        save_invites(config, &all)?;
        Ok(Some(invite))
    })
}

pub fn set_role(config: &Config, name: &str, role: Role) -> Result<()> {
    with(config, name, |u| {
        u.role = role;
        Ok(())
    })
}

/// Also ends everything this person has open.
pub fn set_password(config: &Config, name: &str, password: &str) -> Result<()> {
    check_password(name, password)?;
    let password = hash(password)?;
    with(config, name, |u| {
        u.password = password;
        u.stamp = hex::encode(random_bytes::<8>());
        Ok(())
    })
}

pub fn remove(config: &Config, name: &str) -> Result<()> {
    change(config, |users| users.remove(name).map(|_| ()).ok_or_else(|| anyhow!("there is no user '{name}'")))
}

/// Whether this is the password of this person, who is signed in already.
pub fn confirm(config: &Config, name: &str, password: &str) -> Result<()> {
    let users = load(config)?;
    let user = users.get(name).with_context(|| format!("there is no user '{name}'"))?;
    if !matches(&user.password, password)? {
        bail!("that is not your current password");
    }
    Ok(())
}

// ---- two-step sign-in ----------------------------------------------------

const STEP: u64 = 30;
const LETTERS: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub(crate) fn base32(data: &[u8]) -> String {
    let mut out = String::new();
    for block in data.chunks(5) {
        let mut five = [0u8; 8];
        five[3..3 + block.len()].copy_from_slice(block);
        let n = u64::from_be_bytes(five);
        for i in 0..(block.len() * 8).div_ceil(5) {
            out.push(LETTERS[(n >> (35 - 5 * i) & 31) as usize] as char);
        }
    }
    out
}

fn from_base32(text: &str) -> Option<Vec<u8>> {
    let (mut n, mut bits, mut out) = (0u32, 0, Vec::new());
    for c in text.bytes() {
        n = n << 5 | LETTERS.iter().position(|l| *l == c)? as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
            n &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// RFC 6238 with the values every app uses: SHA-1, 6 digits, 30 seconds.
fn code_at(secret: &[u8], step: u64) -> String {
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("any length is fine");
    mac.update(&step.to_be_bytes());
    let tag = mac.finalize().into_bytes();
    let at = (tag[19] & 15) as usize;
    let n = u32::from_be_bytes([tag[at], tag[at + 1], tag[at + 2], tag[at + 3]]) & 0x7fff_ffff;
    format!("{:06}", n % 1_000_000)
}

/// The step of a code that fits now, also with a clock that is up to 30 seconds off.
fn step_of(secret: &str, code: &str, now: u64) -> Option<u64> {
    let secret = from_base32(secret)?;
    let step = now / STEP;
    [step, step.saturating_sub(1), step + 1].into_iter().find(|s| same(code_at(&secret, *s).as_bytes(), code.as_bytes()))
}

fn now() -> u64 {
    Utc::now().timestamp().max(0) as u64
}

/// What the app on the phone needs.
#[derive(Serialize)]
pub struct Offer {
    pub secret: String,
    /// Rows of the QR code, `#` is dark.
    pub picture: Vec<String>,
}

pub fn offer(name: &str) -> Result<Offer> {
    let secret = base32(&random_bytes::<20>());
    let escape = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    let host = crate::repo::hostname();
    let link = format!("otpauth://totp/cbr%20{}:{}?secret={secret}&issuer=cbr%20{}", escape(&host), escape(name), escape(&host));
    let qr = qrcodegen::QrCode::encode_text(&link, qrcodegen::QrCodeEcc::Medium).map_err(|e| anyhow!("making the QR code: {e}"))?;
    let picture = (0..qr.size()).map(|y| (0..qr.size()).map(|x| if qr.get_module(x, y) { '#' } else { ' ' }).collect()).collect();
    Ok(Offer { secret, picture })
}

fn spare_sum(code: &str) -> String {
    let plain: String = code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect();
    blake3::hash(plain.as_bytes()).to_hex().to_string()
}

/// Switch two-step sign-in on once a code shows that the app works. Returns the spare codes.
pub fn enable_two_step(config: &Config, name: &str, secret: &str, code: &str) -> Result<Vec<String>> {
    enable_at(config, name, secret, code, now)
}

fn enable_at(config: &Config, name: &str, secret: &str, code: &str, now: fn() -> u64) -> Result<Vec<String>> {
    if from_base32(secret).is_none_or(|s| s.len() < 16) {
        bail!("that is not a secret made by cbr");
    }
    let used = step_of(secret, code.trim(), now()).context("that code is not right. Check that the clocks of the phone and of this computer are right")?;
    let codes: Vec<String> = (0..8)
        .map(|_| {
            let c = base32(&random_bytes::<10>());
            format!("{}-{}-{}-{}", &c[..4], &c[4..8], &c[8..12], &c[12..16])
        })
        .collect();
    let spare = codes.iter().map(|c| spare_sum(c)).collect();
    with(config, name, |u| {
        u.two_step = Some(TwoStep { secret: secret.into(), used, spare });
        Ok(())
    })?;
    Ok(codes)
}

pub fn disable_two_step(config: &Config, name: &str) -> Result<()> {
    with(config, name, |u| {
        u.two_step = None;
        Ok(())
    })
}

// ---- signing in ----------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Welcome,
    /// The password is right; now the code from the phone.
    NeedsCode,
    /// The password is right, but nobody has approved the account yet.
    Waiting,
    Wrong,
}

/// Check a name, a password and, where it is switched on, a code. Slow on purpose.
pub fn check(config: &Config, name: &str, password: &str, code: Option<&str>) -> Result<Answer> {
    check_at(config, name, password, code, now)
}

fn check_at(config: &Config, name: &str, password: &str, code: Option<&str>, now: fn() -> u64) -> Result<Answer> {
    let users = load(config)?;
    let Some(user) = users.get(name) else {
        if let Some(r) = requests(config)?.get(name) {
            return Ok(if matches(&r.password, password)? { Answer::Waiting } else { Answer::Wrong });
        }
        // Takes as long as for a real one, so that names cannot be guessed.
        hash(password)?;
        return Ok(Answer::Wrong);
    };
    if !matches(&user.password, password)? {
        return Ok(Answer::Wrong);
    }
    let stamp = user.stamp.clone();
    let code = code.map(str::trim).filter(|c| !c.is_empty());
    if user.two_step.is_some() && code.is_none() {
        return Ok(Answer::NeedsCode);
    }
    // Under the lock, so that one code cannot be used twice at the same time.
    with(config, name, |u| {
        if u.stamp != stamp {
            return Ok(Answer::Wrong);
        }
        if let (Some(two), Some(code)) = (&mut u.two_step, code) {
            match step_of(&two.secret, code, now()) {
                Some(step) if step > two.used => two.used = step,
                Some(_) => return Ok(Answer::Wrong),
                None => {
                    let sum = spare_sum(code);
                    let i = two.spare.iter().position(|s| same(s.as_bytes(), sum.as_bytes()));
                    let Some(i) = i else { return Ok(Answer::Wrong) };
                    two.spare.remove(i);
                }
            }
        } else if u.two_step.is_some() {
            return Ok(Answer::NeedsCode);
        }
        u.last_seen = Some(Utc::now());
        Ok(Answer::Welcome)
    })
}

/// Slows down guessing. Counts by user and by address.
pub struct Brake {
    /// Mistakes that cost nothing.
    free: u32,
    seen: Mutex<HashMap<String, (u32, Instant)>>,
}

impl Brake {
    const FORGET: Duration = Duration::from_secs(3600);

    pub fn new(free: u32) -> Brake {
        Brake { free, seen: Default::default() }
    }

    fn pause(&self, failures: u32) -> Duration {
        match failures.checked_sub(self.free) {
            None => Duration::ZERO,
            Some(n) => Duration::from_secs(30 << n.min(5)), // up to 16 minutes
        }
    }

    /// How long this one still has to wait.
    pub fn wait(&self, key: &str) -> Option<Duration> {
        let map = self.seen.lock().unwrap();
        let (failures, last) = map.get(key)?;
        self.pause(*failures).checked_sub(last.elapsed()).filter(|d| !d.is_zero())
    }

    /// Returns whether it has to wait from now on.
    pub fn failed(&self, key: &str) -> bool {
        let mut map = self.seen.lock().unwrap();
        map.retain(|_, (_, last)| last.elapsed() < Self::FORGET);
        if map.len() > 10_000 {
            map.clear(); // someone tries endless names; the address is counted as well
        }
        let e = map.entry(key.into()).or_insert((0, Instant::now()));
        *e = (e.0 + 1, Instant::now());
        e.0 >= self.free
    }

    pub fn succeeded(&self, key: &str) {
        self.seen.lock().unwrap().remove(key);
    }
}

/// Who is signed in, by the checksum of the token. A restart of cbr ends the sign-ins, except
/// those of people who chose to stay signed in: they are in `sessions.json` in the state folder.
pub struct Sessions {
    file: PathBuf,
    all: Mutex<HashMap<String, Session>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub name: String,
    pub stamp: String,
    /// Stays signed in, also after a restart.
    pub stay: bool,
    /// Such as "Firefox on Linux".
    pub device: String,
    /// The address it was last used from.
    pub from: String,
    pub began: DateTime<Utc>,
    pub seen: DateTime<Utc>,
}

impl Session {
    /// `days` is how long people may stay signed in now. So a shorter time counts at once.
    pub fn until(&self, days: u32) -> DateTime<Utc> {
        self.began + if self.stay { chrono::Duration::days(days.into()) } else { chrono::Duration::hours(12) }
    }
}

impl Sessions {
    /// How exactly `seen` is kept, so that not every request writes the file.
    const SEEN: chrono::Duration = chrono::Duration::minutes(10);

    pub fn load(config: &Config) -> Sessions {
        let file = config.general.state_dir.join("sessions.json");
        let all = match std::fs::read(&file) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
                tracing::warn!("{} is damaged, so everyone has to sign in again: {e}", file.display());
                HashMap::new()
            }),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("reading {}: {e}. Everyone has to sign in again", file.display());
                }
                HashMap::new()
            }
        };
        Sessions { file, all: Mutex::new(all) }
    }

    pub(crate) fn key(token: &str) -> String {
        blake3::hash(token.as_bytes()).to_hex().to_string()
    }

    /// Names a sign-in towards people. Not enough to use it.
    pub fn id(key: &str) -> &str {
        key.get(..16).unwrap_or(key)
    }

    fn save(&self, all: &HashMap<String, Session>) -> Result<()> {
        let staying: BTreeMap<_, _> = all.iter().filter(|(_, s)| s.stay).collect();
        std::fs::create_dir_all(self.file.parent().context("no state folder")?)?;
        replace(&self.file, &serde_json::to_vec_pretty(&staying)?).context("saving the sign-ins")
    }

    /// Returns the token.
    pub fn open(&self, name: &str, stamp: &str, stay: bool, device: &str, from: &str, days: u32) -> String {
        let token = hex::encode(random_bytes::<32>());
        let now = Utc::now();
        let mut all = self.all.lock().unwrap();
        all.retain(|_, s| now < s.until(days));
        all.insert(Self::key(&token), Session { name: name.into(), stamp: stamp.into(), stay, device: device.into(), from: from.into(), began: now, seen: now });
        if stay {
            // Then it lasts until the next restart only, which is no reason to keep someone out.
            if let Err(e) = self.save(&all) {
                tracing::warn!("{e:#}");
            }
        }
        token
    }

    /// The sign-in with this token and its key.
    pub fn find(&self, token: &str, from: &str, days: u32) -> Option<(String, Session)> {
        let (key, now) = (Self::key(token), Utc::now());
        let mut all = self.all.lock().unwrap();
        let s = all.get_mut(&key).filter(|s| now < s.until(days))?;
        let news = now - s.seen >= Self::SEEN || s.from != from;
        if news {
            s.seen = now;
            s.from = from.into();
        }
        let found = s.clone();
        if news && found.stay {
            if let Err(e) = self.save(&all) {
                tracing::warn!("{e:#}");
            }
        }
        Some((key, found))
    }

    /// What this person has open, the last used first.
    pub fn of(&self, name: &str, stamp: &str, days: u32) -> Vec<(String, Session)> {
        let now = Utc::now();
        let all = self.all.lock().unwrap();
        let mut own: Vec<_> = all.iter().filter(|(_, s)| s.name == name && s.stamp == stamp && now < s.until(days)).map(|(k, s)| (k.clone(), s.clone())).collect();
        own.sort_by_key(|(_, s)| std::cmp::Reverse(s.seen));
        own
    }

    /// End the sign-ins that `which` picks. Returns them. If this cannot be saved it is an error
    /// and nothing ends, because they would be back after a restart.
    pub fn end(&self, which: impl Fn(&str, &Session) -> bool) -> Result<Vec<Session>> {
        let mut all = self.all.lock().unwrap();
        let (gone, rest): (HashMap<_, _>, HashMap<_, _>) = all.clone().into_iter().partition(|(k, s)| which(k, s));
        if gone.values().any(|s| s.stay) {
            self.save(&rest)?;
        }
        *all = rest;
        Ok(gone.into_values().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &std::path::Path) -> Config {
        let mut c = Config::default();
        c.general.state_dir = dir.join("state");
        c
    }

    #[test]
    fn codes_are_those_of_the_standard() {
        // RFC 6238, appendix B, last six digits.
        let secret = b"12345678901234567890";
        for (time, code) in [(59, "287082"), (1111111109, "081804"), (1234567890, "005924"), (20000000000, "353130")] {
            assert_eq!(code_at(secret, time / STEP), code);
            assert_eq!(step_of(&base32(secret), code, time + 30), Some(time / STEP));
            assert_eq!(step_of(&base32(secret), code, time + 90), None);
        }
        // RFC 4648
        for (plain, coded) in [("f", "MY"), ("fo", "MZXQ"), ("foo", "MZXW6"), ("foobar", "MZXW6YTBOI")] {
            assert_eq!(base32(plain.as_bytes()), coded);
            assert_eq!(from_base32(coded).unwrap(), plain.as_bytes());
        }
    }

    #[test]
    fn signing_in() {
        // A clock that stands still: on a slow computer the codes would change during the test.
        let now = || 1_800_000_000;
        let tmp = tempfile::tempdir().unwrap();
        let c = config(tmp.path());
        assert!(add(&c, "ann", Role::Viewer, "short").is_err());
        assert!(add(&c, "an n", Role::Viewer, "long enough 1").is_err());
        add(&c, "ann", Role::Viewer, "long enough 1").unwrap();
        assert!(add(&c, "Ann", Role::Admin, "long enough 1").is_err());
        let go = |pw: &str, code: Option<&str>| check_at(&c, "ann", pw, code, now).unwrap();
        assert_eq!(go("long enough 1", None), Answer::Welcome);
        assert_eq!(go("long enough 2", None), Answer::Wrong);
        assert_eq!(check(&c, "bob", "long enough 1", None).unwrap(), Answer::Wrong);

        let secret = offer("ann").unwrap().secret;
        let key = from_base32(&secret).unwrap();
        assert!(enable_at(&c, "ann", &secret, "12345", now).is_err());
        let spare = enable_at(&c, "ann", &secret, &code_at(&key, now() / STEP), now).unwrap();
        assert_eq!(go("long enough 1", None), Answer::NeedsCode);
        assert_eq!(go("long enough 1", Some(" ")), Answer::NeedsCode);
        assert_eq!(go("wrong password", Some(&spare[0])), Answer::Wrong);
        assert_eq!(go("long enough 1", Some("000 000")), Answer::Wrong);
        assert_eq!(go("long enough 1", Some(&code_at(&key, now() / STEP))), Answer::Wrong, "was used to switch it on");
        assert_eq!(go("long enough 1", Some(&spare[0].to_lowercase())), Answer::Welcome);
        assert_eq!(go("long enough 1", Some(&spare[0])), Answer::Wrong, "works once");
        assert_eq!(load(&c).unwrap()["ann"].spare_codes(), 7);
        let next = code_at(&key, now() / STEP + 1);
        assert_eq!(go("long enough 1", Some(&next)), Answer::Welcome);
        assert_eq!(go("long enough 1", Some(&next)), Answer::Wrong);

        let old = load(&c).unwrap()["ann"].stamp.clone();
        set_password(&c, "ann", "something else").unwrap();
        assert_ne!(load(&c).unwrap()["ann"].stamp, old);
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(path(&c)).unwrap().permissions()) & 0o777, 0o600);
        let text = std::fs::read_to_string(path(&c)).unwrap();
        assert!(!text.contains("something else") && !text.contains(&spare[1]));
        std::fs::write(path(&c), "{").unwrap();
        assert!(load(&c).is_err(), "a damaged file is not an empty one");
    }

    #[test]
    fn the_only_person() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(tmp.path());
        assert_eq!(only(&load(&c).unwrap()), None);
        add_first(&c, FIRST, "long enough 1").unwrap();
        assert_eq!(only(&load(&c).unwrap()), Some(FIRST));
        add(&c, "bob", Role::Viewer, "long enough 2").unwrap();
        assert_eq!(only(&load(&c).unwrap()), None);
    }

    #[test]
    fn asking_for_an_account() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(tmp.path());
        add_first(&c, "ann", "long enough 1").unwrap();
        assert_eq!(load(&c).unwrap()["ann"].role, Role::Admin);
        assert!(add_first(&c, "eve", "long enough 1").is_err());

        assert!(ask(&c, "bob", "short", "::1").is_err());
        assert!(ask(&c, "bob", "long enough 2", "::1").unwrap());
        assert!(!ask(&c, "Bob", "long enough 3", "::1").unwrap(), "nobody can change the password of a request");
        assert!(!ask(&c, "ANN", "long enough 3", "::1").unwrap());
        assert_eq!(check(&c, "bob", "long enough 2", None).unwrap(), Answer::Waiting);
        assert_eq!(check(&c, "bob", "long enough 3", None).unwrap(), Answer::Wrong);
        assert!(!load(&c).unwrap().contains_key("bob"));
        assert!(!std::fs::read_to_string(requests_path(&c)).unwrap().contains("long enough"));

        approve(&c, "bob", Role::Operator).unwrap();
        assert_eq!(check(&c, "bob", "long enough 2", None).unwrap(), Answer::Welcome);
        assert_eq!(load(&c).unwrap()["bob"].role, Role::Operator);
        assert!(requests(&c).unwrap().is_empty() && approve(&c, "bob", Role::Admin).is_err());

        ask(&c, "eve", "long enough 4", "::1").unwrap();
        decline(&c, "eve").unwrap();
        assert_eq!(check(&c, "eve", "long enough 4", None).unwrap(), Answer::Wrong);
        assert!(decline(&c, "eve").is_err());

        ask(&c, "old", "long enough 5", "::1").unwrap();
        let mut all = requests(&c).unwrap();
        all.get_mut("old").unwrap().asked -= chrono::Duration::days(REQUEST_DAYS + 1);
        save_requests(&c, &all).unwrap();
        assert!(approve(&c, "old", Role::Viewer).is_err());
    }

    #[test]
    fn invitations_work_once() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(tmp.path());
        add(&c, "ann", Role::Admin, "long enough 1").unwrap();
        let code = invite(&c, Role::Operator, "ann", true).unwrap();
        assert!(!std::fs::read_to_string(invites_path(&c)).unwrap().contains(&code));
        assert!(join(&c, "bob", "long enough 2", "WRONG").unwrap().is_none());
        // Mistakes do not use it up.
        assert!(join(&c, "bob", "short", &code).is_err());
        assert!(join(&c, "Ann", "long enough 2", &code).is_err());
        assert_eq!(join(&c, "bob", "long enough 2", &code).unwrap().unwrap().by, "ann");
        assert_eq!(load(&c).unwrap()["bob"].role, Role::Operator);
        assert!(load(&c).unwrap()["bob"].last_seen.is_some());
        assert!(join(&c, "eve", "long enough 3", &code).unwrap().is_none(), "used");

        let code = invite(&c, Role::Admin, "ann", true).unwrap();
        let id = Sessions::id(&Sessions::key(&code)).to_string();
        assert_eq!(uninvite(&c, &id).unwrap().role, Role::Admin);
        assert!(uninvite(&c, &id).is_err());
        assert!(join(&c, "eve", "long enough 3", &code).unwrap().is_none(), "taken back");

        // Nobody keeps a way in after losing the role.
        let code = invite(&c, Role::Admin, "ann", true).unwrap();
        let other = invite(&c, Role::Viewer, "root", false).unwrap();
        set_role(&c, "ann", Role::Viewer).unwrap();
        assert!(join(&c, "eve", "long enough 3", &code).unwrap().is_none());

        let mut all = invites(&c).unwrap();
        all.values_mut().for_each(|i| i.made -= chrono::Duration::days(INVITE_DAYS));
        save_invites(&c, &all).unwrap();
        assert!(join(&c, "eve", "long enough 3", &other).unwrap().is_none(), "too old");
    }

    #[test]
    fn staying_signed_in() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(tmp.path());
        let file = c.general.state_dir.join("sessions.json");
        let s = Sessions::load(&c);
        let short = s.open("ann", "1", false, "Firefox on Linux", "::1", 30);
        assert!(!file.exists(), "nothing to keep");
        let long = s.open("ann", "1", true, "Edge on Windows", "::1", 30);
        let other = s.open("bob", "2", true, "Chrome on Android", "::1", 30);
        assert_eq!(s.of("ann", "1", 30).len(), 2);
        assert!(s.of("ann", "0", 30).is_empty(), "from before the password changed");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains(&long) && !text.contains(&short));
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);

        // After a restart.
        let s = Sessions::load(&c);
        assert!(s.find(&short, "::1", 30).is_none());
        assert_eq!(s.find(&long, "10.0.0.9", 30).unwrap().1.name, "ann");
        assert!(s.find(&long, "::1", 0).is_none(), "switched off in the settings");
        assert_eq!(Sessions::load(&c).of("ann", "1", 30)[0].1.from, "10.0.0.9");
        let ended = s.end(|_, s| s.name == "ann").unwrap();
        assert_eq!(ended[0].device, "Edge on Windows");
        let s = Sessions::load(&c);
        assert!(s.find(&long, "::1", 30).is_none() && s.find(&other, "::1", 30).is_some());

        // Too old, each kind after its own time.
        let mut old = s.find(&other, "::1", 30).unwrap().1;
        old.began = Utc::now() - chrono::Duration::hours(13);
        assert!(Utc::now() < old.until(30) && Utc::now() > old.until(0));
        old.stay = false;
        assert!(Utc::now() > old.until(30));

        std::fs::write(&file, "{").unwrap();
        assert!(Sessions::load(&c).find(&other, "::1", 30).is_none());
    }

    #[test]
    fn a_sign_out_that_cannot_be_saved_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let c = config(tmp.path());
        let s = Sessions::load(&c);
        let token = s.open("ann", "1", true, "", "::1", 30);
        // A folder with something in it cannot be replaced by a file.
        let file = c.general.state_dir.join("sessions.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir_all(file.join("x")).unwrap();
        assert!(s.end(|_, _| true).is_err());
        assert!(s.find(&token, "::1", 30).is_some());
    }

    #[test]
    fn guessing_gets_slow() {
        let b = Brake::new(5);
        for _ in 0..4 {
            assert!(!b.failed("x"));
        }
        assert!(b.wait("x").is_none());
        assert!(b.failed("x"));
        assert!(b.wait("x").unwrap() > Duration::from_secs(25));
        assert!(b.wait("y").is_none());
        b.succeeded("x");
        assert!(b.wait("x").is_none());
        assert_eq!(b.pause(99), Duration::from_secs(960));
    }
}

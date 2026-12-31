//! Web dashboard, served by `cbr daemon`: job status, history, snapshot browser and "run now".
//! With `manage = true` also settings, restores and downloads.

use crate::browse;
use crate::config::Retention;
use crate::drill::DRILL_PREFIX;
use crate::model::{NodeKind, Tree};
use crate::readiness;
use crate::restore::{self, RestoreOptions};
use crate::guest::{self, Saved, Volume};
use crate::https::{Encrypted, Identity, Peer};
use crate::setup::{self, AlertForm, GuestForm, JobForm, StorageForm};
use crate::users::{self, Answer, Brake, Role, Sessions};
use crate::domains::{self, Codes};
use crate::{audit, fleet, notify, providers};
use crate::repo::Repo;
use crate::scheduler::{self, JobRun, JobRunner, Status, RESTORE_PREFIX};
use anyhow::{bail, Context, Result};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, MatchedPath, Path, Query, RawPathParams, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, RequestExt, Router};
use chrono::{DateTime, Duration, Local, Utc};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::fmt::Write;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};

const INDEX_HTML: &str = include_str!("web/index.html");
const STYLE_CSS: &str = include_str!("web/style.css");
const APP_JS: &str = include_str!("web/app.js");
const SETUP_JS: &str = include_str!("web/setup.js");
const PEOPLE_JS: &str = include_str!("web/people.js");
const COMPUTERS_JS: &str = include_str!("web/computers.js");

/// Everything the page needs comes from this server; it can never be framed.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                   img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Runs shown per job in the overview.
const RECENT_RUNS: usize = 14;
/// Entries returned per folder or search.
const MAX_ENTRIES: usize = 1000;

#[derive(Clone)]
struct AppState {
    runner: Arc<JobRunner>,
    token: Option<String>,
    sessions: Arc<Sessions>,
    /// Slows down guessing of passwords, by user and by address.
    guesses: Arc<(Brake, Brake)>,
    /// The same for asking for accounts, by address.
    signups: Arc<Brake>,
    /// Codes for new accounts, sent by mail.
    codes: Arc<Codes>,
    /// Checking a password takes memory and time: only a few at once.
    checking: Arc<tokio::sync::Semaphore>,
    /// Only this computer can reach the dashboard.
    local: bool,
    /// Host header values accepted when no token is set (DNS-rebinding protection).
    allowed_hosts: Arc<Vec<String>>,
    /// Unlocked repositories: deriving the key from the password is slow on purpose.
    repos: Arc<tokio::sync::Mutex<HashMap<String, Arc<Repo>>>>,
    /// The file listing being browsed, by (repository, snapshot id).
    tree: Arc<tokio::sync::Mutex<Option<OpenTree>>>,
    /// The volumes of the machine being browsed, by (repository, snapshot id, machine).
    machine: Arc<tokio::sync::Mutex<Option<OpenMachine>>>,
    history: Arc<Mutex<Option<CachedHistory>>>,
    stopping: watch::Receiver<bool>,
}

type OpenMachine = ((String, String, String), Arc<Vec<Volume>>);
type OpenTree = ((String, String), Arc<Tree>);

struct CachedHistory {
    modified: SystemTime,
    len: u64,
    runs: Arc<Vec<JobRun>>,
}

/// Bind the listener. Without a token only loopback addresses are allowed.
pub async fn bind(addr: &str, has_token: bool) -> Result<TcpListener> {
    let sock: SocketAddr = addr
        .parse()
        .with_context(|| format!("invalid web listen address '{addr}' (use IP:PORT)"))?;
    if !sock.ip().is_loopback() && !has_token {
        bail!(
            "refusing to serve the dashboard on {sock} without authentication: \
             set `token` in the [web] config section or listen on 127.0.0.1"
        );
    }
    TcpListener::bind(sock)
        .await
        .with_context(|| format!("cannot listen on {sock}"))
}

/// The dashboard. It can be served on several addresses, which then share the sign-ins.
#[derive(Clone)]
pub struct Dashboard(AppState);

pub async fn serve(listener: TcpListener, runner: Arc<JobRunner>, token: Option<String>, stop: watch::Receiver<bool>) -> Result<()> {
    Dashboard::new(runner, token, stop).http(listener).await
}

impl Dashboard {
    pub fn new(runner: Arc<JobRunner>, token: Option<String>, stop: watch::Receiver<bool>) -> Dashboard {
        let sessions = Arc::new(Sessions::load(&runner.config()));
        Dashboard(AppState {
            runner,
            token,
            sessions,
            guesses: Arc::new((Brake::new(5), Brake::new(30))),
            signups: Arc::new(Brake::new(10)),
            codes: Default::default(),
            checking: Arc::new(tokio::sync::Semaphore::new(2)),
            local: false,
            allowed_hosts: Default::default(),
            repos: Default::default(),
            tree: Default::default(),
            machine: Default::default(),
            history: Default::default(),
            stopping: stop,
        })
    }

    pub async fn http(self, listener: TcpListener) -> Result<()> {
        let addr = listener.local_addr()?;
        let mut state = self.0;
        state.local = addr.ip().is_loopback();
        state.allowed_hosts = Arc::new(vec![
            addr.to_string(),
            format!("localhost:{}", addr.port()),
            format!("127.0.0.1:{}", addr.port()),
            format!("[::1]:{}", addr.port()),
        ]);
        let stop = stopped(state.stopping.clone());
        info!("web dashboard listening on http://{addr}");
        axum::serve(listener, pages(state).into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(stop).await?;
        Ok(())
    }

    /// Encrypted. Here nobody comes in without signing in, whatever the address is.
    pub async fn https(self, listener: TcpListener, identity: &Identity) -> Result<()> {
        let listener = Encrypted::new(listener, identity)?;
        let stop = stopped(self.0.stopping.clone());
        info!("web dashboard listening on https://{}, certificate {}", axum::serve::Listener::local_addr(&listener)?, identity.fingerprint);
        let app = pages(self.0).layer(middleware::map_request(|mut req: Request| async move {
            if let Some(ConnectInfo(Peer(from))) = req.extensions().get::<ConnectInfo<Peer>>().copied() {
                req.extensions_mut().insert(ConnectInfo(from));
            }
            req
        }));
        axum::serve(listener, app.into_make_service_with_connect_info::<Peer>()).with_graceful_shutdown(stop).await?;
        Ok(())
    }
}

async fn stopped(mut stop: watch::Receiver<bool>) {
    let _ = stop.changed().await;
}

fn pages(state: AppState) -> Router {
    let may = |role: Role| middleware::from_fn(move |req, next| at_least(role, req, next));
    let restoring = Router::new()
        .route("/api/repositories/{name}/snapshots/{id}/download", get(download))
        .route("/api/repositories/{name}/snapshots/{id}/machines", get(machines))
        .route("/api/repositories/{name}/snapshots/{id}/machines/files", get(machine_files))
        .route("/api/repositories/{name}/snapshots/{id}/machines/download", get(machine_download))
        .route("/api/repositories/{name}/snapshots/{id}/machines/places", get(machine_places))
        .route("/api/jobs/{name}/pictures", get(pictures))
        .route("/api/jobs/{name}/pictures/{file}", get(picture))
        .route("/api/restore", post(restore_now))
        .route("/api/setup/folders", get(folders))
        .route("/api/restore-machine", post(restore_machine))
        .route_layer(may(Role::Restorer));
    let settings = Router::new()
        .route("/api/repositories/{name}/snapshots/{id}/trust", post(trust))
        .route("/api/users", get(people).post(add_person))
        .route("/api/users/{name}", axum::routing::put(change_person).delete(remove_person))
        .route("/api/invites", get(open_invites).post(invite))
        .route("/api/invites/{id}", delete(uninvite))
        .route("/api/requests", get(waiting))
        .route("/api/requests/{name}", post(approve).delete(decline))
        .route("/api/setup/computers", get(computer_links).post(add_computers))
        .route("/api/setup/computers/{id}", delete(remove_computer))
        .route("/api/setup/computers/links/{id}", delete(drop_computer_link))
        .route("/api/audit", get(audit_log))
        .route("/api/setup/providers", get(|| async { Json(providers::all()) }))
        .route("/api/setup/storage", post(add_storage))
        .route("/api/setup/storage/test", post(test_storage))
        .route("/api/setup/storage/{name}", delete(remove_storage))
        .route("/api/setup/guests", post(guests))
        .route("/api/setup/jobs/{name}", get(job_form).post(add_job).put(change_job).delete(remove_job))
        .route("/api/setup/alerts", get(alerts).put(save_alerts))
        .route("/api/setup/alerts/test", post(test_alerts))
        .route("/api/setup/sign-up", get(sign_up_settings).put(save_sign_up))
        .route_layer(may(Role::Admin));
    let manage = restoring
        .merge(settings)
        .route_layer(middleware::from_fn_with_state(state.clone(), managers_only));
    let operating = Router::new()
        .route("/api/jobs/{name}/run", post(run_now))
        .route("/api/jobs/{name}/drill", post(drill_now))
        .route("/api/repositories/{name}/check", post(check_now))
        .route("/api/computers/{id}/jobs/{name}/run", post(run_there))
        .route_layer(may(Role::Operator));
    let protected = Router::new()
        .route("/api/overview", get(overview))
        .route("/api/history", get(history))
        .route("/api/computers", get(computers))
        .route("/api/account", get(account))
        .route("/api/account/password", axum::routing::put(change_password))
        .route("/api/account/two-step", post(offer_two_step).put(enable_two_step).delete(disable_two_step))
        .route("/api/account/sessions", get(own_sessions).delete(end_other_sessions))
        .route("/api/account/sessions/{id}", delete(end_session))
        .route("/api/logout", post(sign_out))
        .route("/api/repositories/{name}/snapshots", get(snapshots))
        .route("/api/repositories/{name}/snapshots/{id}/files", get(files))
        .route("/metrics", get(metrics))
        .merge(operating)
        .merge(manage)
        .route_layer(middleware::from_fn_with_state(state.clone(), guard));
    Router::new()
        .route("/", get(|| async { asset("text/html; charset=utf-8", INDEX_HTML) }))
        .route("/style.css", get(|| async { asset("text/css; charset=utf-8", STYLE_CSS) }))
        .route("/app.js", get(|| async { asset("text/javascript; charset=utf-8", APP_JS) }))
        .route("/setup.js", get(|| async { asset("text/javascript; charset=utf-8", SETUP_JS) }))
        .route("/people.js", get(|| async { asset("text/javascript; charset=utf-8", PEOPLE_JS) }))
        .route("/computers.js", get(|| async { asset("text/javascript; charset=utf-8", COMPUTERS_JS) }))
        .route("/healthz", get(|| async { Json(json!({ "status": "ok" })) }))
        .route("/api/login", get(ways_in).post(sign_in))
        .route("/api/signup", post(sign_up))
        // For computers, which bring the code of a link or their own key.
        .route("/api/fleet/join", post(computer_joins))
        .route("/api/fleet/report", post(computer_reports).layer(DefaultBodyLimit::max(fleet::MAX_REPORT)))
        .merge(protected)
        .layer(middleware::map_response(security_headers))
        .with_state(state)
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

async fn security_headers(mut res: Response) -> Response {
    let headers = res.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    res
}

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn internal(e: anyhow::Error) -> Response {
    warn!("dashboard request failed: {e:#}");
    error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

/// Who sent a request.
#[derive(Clone)]
struct Who {
    name: String,
    role: Role,
    /// One of `cbr user`, not the access token.
    person: bool,
    two_step: bool,
    from: String,
    /// The key of the sign-in, for people.
    session: Option<String>,
    /// It lasts longer than a restart.
    stay: bool,
}

const TOKEN_NAME: &str = "access token";

/// Put into an answer to say in the audit log what was done exactly.
#[derive(Clone)]
struct Detail(String);

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

fn known_host(st: &AppState, headers: &HeaderMap) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    st.allowed_hosts.iter().any(|h| h == host)
}

/// Whether the password alone is enough to say who it is: only on this computer. From elsewhere a
/// name is needed, so that strangers learn nothing and cannot make the only person wait.
fn nameless(st: &AppState, headers: &HeaderMap) -> bool {
    st.local && known_host(st, headers)
}

/// Find out who it is. `Err` is the answer when nobody is signed in.
async fn identify(st: &AppState, headers: &HeaderMap, from: String) -> std::result::Result<Who, Response> {
    let given = bearer(headers);
    if let (Some(given), Some(token)) = (given, &st.token) {
        if users::same(given.as_bytes(), token.as_bytes()) {
            return Ok(Who { name: TOKEN_NAME.into(), role: Role::Admin, person: false, two_step: false, from, session: None, stay: false });
        }
    }
    let config = st.runner.config();
    let users = users::load(&config).map_err(internal)?;
    if let Some((key, s)) = given.and_then(|t| st.sessions.find(t, &from, config.web.stay_days())) {
        // Read each time, so that a changed role or password counts at once.
        if let Some(u) = users.get(&s.name).filter(|u| u.stamp == s.stamp) {
            return Ok(Who { role: u.role, two_step: u.has_two_step(), name: s.name, person: true, from, session: Some(key), stay: s.stay });
        }
    }
    if st.token.is_none() && users.is_empty() && st.local {
        if !known_host(st, headers) {
            return Err(error(StatusCode::FORBIDDEN, "unexpected Host header; set a [web] token to use another host name"));
        }
        return Ok(Who { name: "anyone on this computer".into(), role: Role::Admin, person: false, two_step: false, from, session: None, stay: false });
    }
    if given.is_some() {
        warn!("dashboard request from {from} with a wrong token or an old sign-in");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Err(error(StatusCode::UNAUTHORIZED, "missing or invalid token"))
}

/// A custom header cannot be sent cross-site without a CORS preflight, which this server never
/// approves: blocks drive-by "run job" requests.
fn forged(method: &Method, headers: &HeaderMap) -> bool {
    !method.is_safe() && !headers.contains_key("x-cbr")
}

/// Authentication, request-forgery protection and audit log for every API route.
async fn guard(State(st): State<AppState>, ConnectInfo(addr): ConnectInfo<SocketAddr>, mut req: Request, next: Next) -> Response {
    let who = match identify(&st, req.headers(), addr.ip().to_canonical().to_string()).await {
        Ok(who) => who,
        Err(res) => return res,
    };
    if forged(req.method(), req.headers()) {
        return error(StatusCode::FORBIDDEN, "missing X-CBR header");
    }
    let own = |p: &str| p.starts_with("/api/account") || p == "/api/logout";
    if who.person && !who.two_step && st.runner.config().web.require_two_step && !own(req.uri().path()) {
        let body = json!({ "error": "set up two-step sign-in first", "needs_two_step": true });
        return (StatusCode::FORBIDDEN, Json(body)).into_response();
    }
    let done = action(&mut req).await;
    req.extensions_mut().insert(who.clone());
    let res = next.run(req).await;
    if let Some((action, target)) = done {
        let target = res.extensions().get::<Detail>().map_or(target, |d| d.0.clone());
        let ok = res.status().is_success();
        st.audit(audit::Entry::new(&who.name, &who.from, action, &target, ok)).await;
    }
    res
}

/// What a request does, for the audit log. None if it only looks at something.
async fn action(req: &mut Request) -> Option<(&'static str, String)> {
    let route = req.extensions().get::<MatchedPath>()?.as_str().to_string();
    let parts: Vec<String> = match req.extract_parts::<RawPathParams>().await {
        Ok(p) => p.iter().map(|(_, v)| v.to_string()).collect(),
        Err(_) => Vec::new(),
    };
    let query = Query::<HashMap<String, String>>::try_from_uri(req.uri()).map(|q| q.0).unwrap_or_default();
    let asked = |k: &str| query.get(k).map(String::as_str).unwrap_or_default();
    let name = parts.first().cloned().unwrap_or_default();
    let short = |id: &String| id.chars().take(8).collect::<String>();
    let backup = || parts.get(1).map(|id| format!("backup {} in {name}", short(id))).unwrap_or_default();
    Some(match (req.method().as_str(), route.trim_start_matches("/api/")) {
        ("GET", "repositories/{name}/snapshots/{id}/download") => ("download a file", format!("{} from {}", asked("path"), backup())),
        ("GET", "repositories/{name}/snapshots/{id}/machines/download") => ("download a file", format!("{} of {} from {}", asked("path"), asked("machine"), backup())),
        ("GET" | "HEAD", _) => return None,
        (_, "setup/storage/test" | "setup/guests" | "setup/alerts/test" | "account/two-step") if req.method() == Method::POST => return None,
        (_, "logout") => ("sign out", String::new()),
        ("DELETE", "account/sessions/{id}") => ("sign out a device", name),
        ("DELETE", "account/sessions") => ("sign out everywhere else", name),
        (_, "jobs/{name}/run") => ("start a backup", name),
        (_, "jobs/{name}/drill") => ("start a restore drill", name),
        (_, "repositories/{name}/check") => ("start a check", name),
        (_, "repositories/{name}/snapshots/{id}/trust") => ("clear a ransomware alarm", backup()),
        (_, "restore") => ("restore files", name),
        (_, "restore-machine") => ("restore a machine", name),
        ("POST", "setup/storage") => ("add storage", name),
        ("DELETE", "setup/storage/{name}") => ("remove storage", name),
        ("POST", "setup/jobs/{name}") => ("add a job", name),
        ("PUT", "setup/jobs/{name}") => ("change a job", name),
        ("DELETE", "setup/jobs/{name}") => ("delete a job", name),
        ("PUT", "setup/alerts") => ("change the alerts", name),
        ("PUT", "setup/sign-up") => ("change who can create an account", name),
        ("POST", "users") => ("add a user", name),
        ("PUT", "users/{name}") => ("change a user", name),
        ("DELETE", "users/{name}") => ("delete a user", name),
        ("POST", "invites") => ("invite someone", name),
        ("DELETE", "invites/{id}") => ("take an invitation back", name),
        ("POST", "setup/computers") => ("make a link for other computers", name),
        ("DELETE", "setup/computers/{id}") => ("remove a computer", name),
        ("DELETE", "setup/computers/links/{id}") => ("take back a link for other computers", name),
        (_, "computers/{id}/jobs/{name}/run") => ("start a backup on another computer", name),
        ("POST", "requests/{name}") => ("approve an account", name),
        ("DELETE", "requests/{name}") => ("decline an account", name),
        ("PUT", "account/password") => ("change the own password", name),
        ("PUT", "account/two-step") => ("switch two-step sign-in on", name),
        ("DELETE", "account/two-step") => ("switch two-step sign-in off", name),
        (_, other) => ("change", other.to_string()),
    })
}

async fn at_least(role: Role, req: Request, next: Next) -> Response {
    match req.extensions().get::<Who>() {
        Some(who) if who.role >= role => next.run(req).await,
        Some(who) => error(StatusCode::FORBIDDEN, format!("this needs the role '{role}'; {} has '{}'", who.name, who.role)),
        None => error(StatusCode::UNAUTHORIZED, "missing or invalid token"),
    }
}

// ---- signing in and people ------------------------------------------------

/// Whether the sign-in asks for a name or only for the token, and how long one can stay.
async fn ways_in(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let config = st.runner.config();
    match users::load(&config) {
        Ok(u) => Json(json!({ "users": !u.is_empty(), "stay_days": config.web.stay_days(),
            // There is one person, whose name need not be asked.
            "alone": nameless(&st, &headers) && users::only(&u).is_some(),
            // The first person needs the access token, all others an administrator.
            "first": u.is_empty() && st.token.is_some(), "sign_up": !u.is_empty() && config.web.sign_up.unwrap_or(true),
            "domains": config.web.sign_up_domains.iter().map(|d| domains::tidy(d)).collect::<Vec<_>>() }))
        .into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct SignIn {
    /// May be empty on this computer if there is only one person.
    #[serde(default)]
    user: String,
    password: String,
    code: Option<String>,
    /// Stay signed in, also after a restart of cbr.
    #[serde(default)]
    stay: bool,
}

/// What a sign-in was made with, in words. Only a hint: anyone can send any text here.
fn device(headers: &HeaderMap) -> String {
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let first = |names: &[(&str, &'static str)]| names.iter().find(|(mark, _)| agent.contains(mark)).map(|(_, name)| *name);
    // The order matters: most of them also claim to be the later ones.
    let program = first(&[("Edg", "Edge"), ("OPR/", "Opera"), ("Firefox/", "Firefox"), ("FxiOS/", "Firefox"), ("Chrome/", "Chrome"), ("CriOS/", "Chrome"), ("Safari/", "Safari"), ("AppleWebKit/", "App")]);
    let system = first(&[("Android", "Android"), ("iPhone", "iPhone"), ("iPad", "iPad"), ("Windows", "Windows"), ("Mac OS X", "macOS"), ("CrOS", "ChromeOS"), ("Linux", "Linux")]);
    match (program, system) {
        (Some(p), Some(s)) => format!("{p} on {s}"),
        (Some(one), None) | (None, Some(one)) => one.into(),
        (None, None) => "Another program".into(),
    }
}

fn later(wait: std::time::Duration) -> Response {
    let minutes = wait.as_secs().div_ceil(60);
    error(StatusCode::TOO_MANY_REQUESTS, format!("too many wrong tries. Wait {minutes} minute{} and try again", if minutes == 1 { "" } else { "s" }))
}

async fn sign_in(State(st): State<AppState>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(form): Json<SignIn>) -> Response {
    if forged(&Method::POST, &headers) {
        return error(StatusCode::FORBIDDEN, "missing X-CBR header");
    }
    let from = addr.ip().to_canonical().to_string();
    let name = match form.user.trim() {
        "" if nameless(&st, &headers) => users::load(&st.runner.config()).map(|u| users::only(&u).unwrap_or_default().to_string()),
        given => users::known_as(&st.runner.config(), given),
    };
    let name = match name {
        Ok(name) if name.is_empty() => return error(StatusCode::UNAUTHORIZED, "enter your name too"),
        Ok(name) => name,
        Err(e) => return internal(e),
    };
    let Ok(_turn) = st.checking.acquire().await else { return error(StatusCode::SERVICE_UNAVAILABLE, "cbr is shutting down") };
    if let Some(wait) = st.guesses.0.wait(&name).max(st.guesses.1.wait(&from)) {
        return later(wait);
    }
    if form.password.len() > 4000 {
        return error(StatusCode::UNAUTHORIZED, "wrong user name or password");
    }
    let (config, user, coded) = (st.runner.config(), name.clone(), form.code.is_some());
    let named = !form.user.trim().is_empty();
    let days = config.web.stay_days();
    let stay = form.stay && days > 0;
    let checked = tokio::task::spawn_blocking(move || {
        let answer = users::check(&config, &user, &form.password, form.code.as_deref())?;
        let stamp = users::load(&config)?.get(&user).map(|u| u.stamp.clone()).unwrap_or_default();
        anyhow::Ok((answer, stamp))
    });
    match checked.await.unwrap_or_else(|e| Err(e.into())) {
        Ok((Answer::Welcome, stamp)) => {
            st.guesses.0.succeeded(&name);
            let how = if stay { format!("stays signed in for {days} days") } else { String::new() };
            st.audit(audit::Entry::new(&name, &from, "sign in", &how, true)).await;
            Json(json!({ "token": st.sessions.open(&name, &stamp, stay, &device(&headers), &from, days) })).into_response()
        }
        Ok((Answer::NeedsCode, _)) => (StatusCode::UNAUTHORIZED, Json(json!({ "error": "", "needs_code": true }))).into_response(),
        Ok((Answer::Waiting, _)) => error(StatusCode::UNAUTHORIZED, "an administrator has not approved your account yet"),
        Ok((Answer::Wrong, _)) => {
            let blocked = st.guesses.0.failed(&name) | st.guesses.1.failed(&from);
            warn!("wrong sign-in as '{}' from {from}", name.escape_debug());
            st.audit(audit::Entry::new(&name, &from, "sign in", if blocked { "wrong too often, has to wait" } else { "" }, false)).await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            error(StatusCode::UNAUTHORIZED, if coded { "wrong password or code. Each code works once" } else if !named { "wrong password" } else { "wrong user name or password" })
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignUp {
    /// The first person may leave it out.
    #[serde(default)]
    user: String,
    password: String,
    /// The access token, for the first person.
    token: Option<String>,
    /// The code of an invitation.
    invite: Option<String>,
    /// The code that was mailed to the address in `user`.
    code: Option<String>,
    #[serde(default)]
    stay: bool,
}

/// Make an account: at once with an invitation, and for the first person, who shows the access
/// token. All others wait until an administrator approves theirs.
async fn sign_up(State(st): State<AppState>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(form): Json<SignUp>) -> Response {
    if forged(&Method::POST, &headers) {
        return error(StatusCode::FORBIDDEN, "missing X-CBR header");
    }
    let (name, from) = (form.user.trim().to_string(), addr.ip().to_canonical().to_string());
    let Ok(turn) = st.checking.acquire().await else { return error(StatusCode::SERVICE_UNAVAILABLE, "cbr is shutting down") };
    let config = st.runner.config();
    if let Some(code) = form.invite {
        if let Some(wait) = st.guesses.1.wait(&from) {
            return later(wait);
        }
        let user = name.clone();
        let joined = st.apart(move |c| {
            let invite = users::join(c, &user, &form.password, &code)?;
            Ok((invite, users::load(c)?.get(&user).map(|u| u.stamp.clone()).unwrap_or_default()))
        });
        return match joined.await {
            Ok((Some(invite), stamp)) => {
                st.audit(audit::Entry::new(&name, &from, "join by invitation", &format!("as {}, invited by {}", invite.role, invite.by), true)).await;
                let days = config.web.stay_days();
                Json(json!({ "token": st.sessions.open(&name, &stamp, form.stay && days > 0, &device(&headers), &from, days) })).into_response()
            }
            Ok((None, _)) => {
                st.guesses.1.failed(&from);
                warn!("wrong or old invitation from {from}");
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                error(StatusCode::UNAUTHORIZED, "this invitation was used already or has ended. Ask for a new one")
            }
            Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
        };
    }
    if let Some(given) = form.token {
        if let Some(wait) = st.guesses.1.wait(&from) {
            return later(wait);
        }
        if !st.token.as_ref().is_some_and(|t| users::same(t.as_bytes(), given.as_bytes())) {
            st.guesses.1.failed(&from);
            warn!("wrong access token for the first account from {from}");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            return error(StatusCode::UNAUTHORIZED, "that is not the access token");
        }
        let name = if name.is_empty() { users::FIRST.to_string() } else { name };
        let user = name.clone();
        let made = st.apart(move |c| {
            users::add_first(c, &user, &form.password)?;
            Ok(users::load(c)?.get(&user).map(|u| u.stamp.clone()).unwrap_or_default())
        });
        return match made.await {
            Ok(stamp) => {
                st.audit(audit::Entry::new(&name, &from, "create the first account", "", true)).await;
                let days = config.web.stay_days();
                Json(json!({ "token": st.sessions.open(&name, &stamp, form.stay && days > 0, &device(&headers), &from, days) })).into_response()
            }
            Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
        };
    }
    if !config.web.sign_up.unwrap_or(true) {
        return error(StatusCode::FORBIDDEN, "ask an administrator for an account");
    }
    match users::load(&config) {
        Ok(u) if u.is_empty() => return error(StatusCode::FORBIDDEN, "the first account needs the access token"),
        Ok(_) => {}
        Err(e) => return internal(e),
    }
    if !config.web.sign_up_domains.is_empty() {
        let Some(address) = domains::address(&config, &name) else {
            let all: Vec<String> = config.web.sign_up_domains.iter().map(|d| domains::tidy(d)).collect();
            return error(StatusCode::FORBIDDEN, format!("only people with a mail address at {} can create an account", all.join(" or ")));
        };
        // A slow mail server must not keep others from signing in.
        drop(turn);
        return sign_up_by_mail(st, address, from, &device(&headers), form).await;
    }
    if let Some(wait) = st.signups.wait(&from) {
        let minutes = wait.as_secs().div_ceil(60);
        return error(StatusCode::TOO_MANY_REQUESTS, format!("too many new accounts from this address. Try again in {minutes} min"));
    }
    let (user, address) = (name.clone(), from.clone());
    match st.apart(move |c| users::ask(c, &user, &form.password, &address)).await {
        Ok(new) => {
            st.signups.failed(&from);
            if new {
                st.audit(audit::Entry::new(&name, &from, "ask for an account", "", true)).await;
            } else {
                warn!("someone at {from} asked for an account with the name '{}', which is taken", name.escape_debug());
            }
            // The same answer for a name that is taken, so that names cannot be guessed.
            (StatusCode::ACCEPTED, Json(json!({ "waiting": true }))).into_response()
        }
        Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    }
}

/// First send a code to the address, then make the account for whoever knows it. The password comes
/// with the code, so that it is the one of that person.
async fn sign_up_by_mail(st: AppState, address: String, from: String, device: &str, form: SignUp) -> Response {
    let config = st.runner.config();
    if let Err(e) = users::fits(&address, &form.password) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}"));
    }
    let Some(code) = form.code else {
        if let Some(wait) = st.signups.wait(&from) {
            let minutes = wait.as_secs().div_ceil(60);
            return error(StatusCode::TOO_MANY_REQUESTS, format!("too many new accounts from this address. Try again in {minutes} min"));
        }
        st.signups.failed(&from);
        let Some(mail) = &config.email else { return error(StatusCode::FORBIDDEN, "ask an administrator for an account") };
        let (known, code) = match (users::load(&config), st.codes.make(&address)) {
            (Ok(all), Ok(code)) => (all.contains_key(&users::known_as(&config, &address).unwrap_or_default()), code),
            (Err(e), _) => return internal(e),
            (_, Err(e)) => return error(StatusCode::TOO_MANY_REQUESTS, format!("{e:#}")),
        };
        let here = crate::repo::hostname();
        // The one who asks gets the same answer either way: only the owner learns about the account.
        let text = match known {
            true => format!("Someone wanted to create an account for this address in Backup and Recovery on {here}.\nYou have one already: sign in with this address and your password.\nIf this was not you, there is nothing to do.\n"),
            false => format!("Your code for Backup and Recovery on {here}:\n\n    {} {}\n\nEnter it where you created the account, within {} minutes. Give it to nobody.\nIf this was not you, there is nothing to do.\n", &code[..4], &code[4..], domains::CODE_MINUTES),
        };
        if let Err(e) = notify::send_to(mail, &address, "Your account in Backup and Recovery", text).await {
            warn!("could not mail a code for a new account: {e:#}");
            return error(StatusCode::BAD_GATEWAY, "the mail with the code could not be sent. Ask an administrator");
        }
        st.audit(audit::Entry::new(&address, &from, "ask for a code by mail", "", true)).await;
        return (StatusCode::ACCEPTED, Json(json!({ "code_sent": true, "minutes": domains::CODE_MINUTES }))).into_response();
    };
    if let Some(wait) = st.guesses.1.wait(&from) {
        return later(wait);
    }
    if !st.codes.take(&address, &code) {
        st.guesses.1.failed(&from);
        warn!("wrong code for a new account from {from}");
        st.audit(audit::Entry::new(&address, &from, "create an account by mail", "wrong code", false)).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        return error(StatusCode::UNAUTHORIZED, "that code is wrong or too old. After a few wrong tries you need a new one");
    }
    let role = config.web.sign_up_role.unwrap_or(Role::Viewer);
    let user = address.clone();
    let made = st.apart(move |c| {
        users::add_owner(c, &user, role, &form.password)?;
        Ok(users::load(c)?.get(&user).map(|u| u.stamp.clone()).unwrap_or_default())
    });
    match made.await {
        Ok(stamp) => {
            st.audit(audit::Entry::new(&address, &from, "create an account by mail", &format!("as {role}"), true)).await;
            let days = config.web.stay_days();
            Json(json!({ "token": st.sessions.open(&address, &stamp, form.stay && days > 0, device, &from, days) })).into_response()
        }
        Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    }
}

async fn open_invites(State(st): State<AppState>) -> Response {
    match users::invites(&st.runner.config()) {
        Ok(all) => Json(all.iter().map(|(key, i)| json!({ "id": Sessions::id(key), "role": i.role, "by": i.by, "until": i.until() })).collect::<Vec<_>>()).into_response(),
        Err(e) => internal(e),
    }
}

async fn invite(State(st): State<AppState>, Extension(who): Extension<Who>, Json(form): Json<Approval>) -> Response {
    let address = crate::https::address(&st.runner.config());
    let made = st.apart(move |c| users::invite(c, form.role, &who.name, who.person));
    let mut res = answer(made.await.map(|code| json!({ "code": code, "days": users::INVITE_DAYS, "address": address })));
    res.extensions_mut().insert(Detail(format!("as {}", form.role)));
    res
}

async fn uninvite(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    match st.apart(move |c| users::uninvite(c, &id)).await {
        Ok(i) => {
            let mut res = Json(json!({})).into_response();
            res.extensions_mut().insert(Detail(format!("as {}, invited by {}", i.role, i.by)));
            res
        }
        Err(e) => error(StatusCode::NOT_FOUND, format!("{e:#}")),
    }
}

/// Who waits for an account.
async fn waiting(State(st): State<AppState>) -> Response {
    match users::requests(&st.runner.config()) {
        Ok(all) => Json(all.iter().map(|(name, r)| json!({ "name": name, "asked": r.asked, "from": r.from })).collect::<Vec<_>>()).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    role: Role,
}

async fn approve(State(st): State<AppState>, Path(name): Path<String>, Json(form): Json<Approval>) -> Response {
    let detail = Detail(format!("{name} as {}", form.role));
    let mut res = answer(st.apart(move |c| users::approve(c, &name, form.role)).await);
    res.extensions_mut().insert(detail);
    res
}

async fn decline(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    answer(st.apart(move |c| users::decline(c, &name)).await)
}

// ---- other computers ------------------------------------------------------

/// A computer joins with the code of a link.
async fn computer_joins(State(st): State<AppState>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(form): Json<fleet::Joining>) -> Response {
    if forged(&Method::POST, &headers) {
        return error(StatusCode::FORBIDDEN, "missing X-CBR header");
    }
    let from = addr.ip().to_canonical().to_string();
    match st.apart(move |c| fleet::admit(c, &form)).await {
        Ok(Some((joined, by))) => {
            st.audit(audit::Entry::new(joined.name(), &from, "join as a computer", &format!("with a link of {by}"), true)).await;
            Json(joined).into_response()
        }
        Ok(None) => {
            warn!("wrong or old link to join from {from}");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            error(StatusCode::UNAUTHORIZED, "this link was used already or has ended. Make a new one")
        }
        Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    }
}

async fn computer_reports(State(st): State<AppState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if forged(&Method::POST, &headers) {
        return error(StatusCode::FORBIDDEN, "missing X-CBR header");
    }
    let key = bearer(&headers).unwrap_or_default().to_string();
    match st.apart(move |c| fleet::receive(c, &key, &body)).await {
        Ok(Some(start)) => Json(json!({ "start": start })).into_response(),
        Ok(None) => {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            error(StatusCode::UNAUTHORIZED, "this computer was removed from the list. Join again with a new link")
        }
        Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    }
}

async fn computers(State(st): State<AppState>) -> Response {
    answer(st.apart(fleet::list).await)
}

async fn run_there(State(st): State<AppState>, Path((id, job)): Path<(String, String)>) -> Response {
    let wanted = job.clone();
    match st.apart(move |c| fleet::start(c, &id, &wanted)).await {
        Ok(name) => {
            let mut res = (StatusCode::ACCEPTED, Json(json!({ "started": true }))).into_response();
            res.extensions_mut().insert(Detail(format!("{job} on {name}")));
            res
        }
        Err(e) => error(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

async fn computer_links(State(st): State<AppState>) -> Response {
    let all = st.apart(fleet::links).await;
    answer(all.map(|all| all.iter().map(|(key, l)| json!({ "id": Sessions::id(key), "by": l.by, "left": l.left, "until": l.until() })).collect::<Vec<_>>()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewLink {
    count: u32,
}

async fn add_computers(State(st): State<AppState>, Extension(who): Extension<Who>, Json(form): Json<NewLink>) -> Response {
    let made = st.apart(move |c| {
        let (address, print) = fleet::door(c)?.unzip();
        let code = fleet::new_link(c, form.count, &who.name, who.person)?;
        Ok(json!({ "code": code, "address": address, "print": print }))
    });
    let mut res = answer(made.await);
    res.extensions_mut().insert(Detail(format!("for {}", form.count)));
    res
}

async fn drop_computer_link(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    answer(st.apart(move |c| fleet::drop_link(c, &id)).await)
}

async fn remove_computer(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    match st.apart(move |c| fleet::remove(c, &id)).await {
        Ok(name) => {
            let mut res = Json(json!({})).into_response();
            res.extensions_mut().insert(Detail(name));
            res
        }
        Err(e) => error(StatusCode::NOT_FOUND, format!("{e:#}")),
    }
}

async fn sign_out(State(st): State<AppState>, Extension(who): Extension<Who>) -> Response {
    match st.sessions.end(|key, _| who.session.as_deref() == Some(key)) {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => internal(e),
    }
}

/// Where this person is signed in.
async fn own_sessions(State(st): State<AppState>, Extension(who): Extension<Who>) -> Response {
    let config = st.runner.config();
    let days = config.web.stay_days();
    let stamp = match users::load(&config) {
        Ok(u) => u.get(&who.name).filter(|_| who.person).map(|u| u.stamp.clone()).unwrap_or_default(),
        Err(e) => return internal(e),
    };
    let own = if who.person { st.sessions.of(&who.name, &stamp, days) } else { Vec::new() };
    let rows = own.iter().map(|(key, s)| {
        json!({ "id": Sessions::id(key), "device": s.device, "from": s.from, "began": s.began, "seen": s.seen, "until": s.until(days),
            "stay": s.stay, "current": who.session.as_ref() == Some(key) })
    });
    Json(rows.collect::<Vec<_>>()).into_response()
}

async fn end_session(State(st): State<AppState>, Extension(who): Extension<Who>, Path(id): Path<String>) -> Response {
    match st.sessions.end(|key, s| who.person && s.name == who.name && Sessions::id(key) == id) {
        Ok(gone) => match gone.first() {
            Some(s) => {
                let mut res = Json(json!({})).into_response();
                res.extensions_mut().insert(Detail(format!("{}, last used from {}", s.device, s.from)));
                res
            }
            None => error(StatusCode::NOT_FOUND, "that device is not signed in any more"),
        },
        Err(e) => internal(e),
    }
}

async fn end_other_sessions(State(st): State<AppState>, Extension(who): Extension<Who>) -> Response {
    match st.sessions.end(|key, s| who.person && s.name == who.name && who.session.as_deref() != Some(key)) {
        Ok(gone) => Json(json!({ "ended": gone.len() })).into_response(),
        Err(e) => internal(e),
    }
}

async fn account(State(st): State<AppState>, Extension(who): Extension<Who>) -> Response {
    let users = match users::load(&st.runner.config()) {
        Ok(u) => u,
        Err(e) => return internal(e),
    };
    let spare = users.get(&who.name).filter(|_| who.person).map(|u| u.spare_codes());
    Json(json!({ "name": who.name, "role": who.role, "person": who.person, "two_step": who.two_step, "spare_codes": spare,
        "require_two_step": st.runner.config().web.require_two_step })).into_response()
}

impl AppState {
    async fn audit(&self, entry: audit::Entry) {
        let config = self.runner.config();
        let _ = tokio::task::spawn_blocking(move || audit::note(&config, entry)).await;
    }

    /// Do something with the own account after the password was given again.
    async fn own<T: Send + 'static>(&self, who: &Who, password: String, work: impl FnOnce(&crate::config::Config, &str) -> Result<T> + Send + 'static) -> std::result::Result<T, Response> {
        if !who.person {
            return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "you are signed in with the access token, which has no account"));
        }
        let Ok(_turn) = self.checking.acquire().await else { return Err(error(StatusCode::SERVICE_UNAVAILABLE, "cbr is shutting down")) };
        // Someone at an unlocked computer must not be able to guess either.
        if let Some(wait) = self.guesses.0.wait(&who.name) {
            return Err(later(wait));
        }
        let (config, name) = (self.runner.config(), who.name.clone());
        let done = tokio::task::spawn_blocking(move || match users::confirm(&config, &name, &password) {
            Ok(()) => Ok(work(&config, &name)),
            Err(e) => Err(e),
        });
        match done.await.unwrap_or_else(|e| Err(e.into())) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}"))),
            Err(e) => {
                self.guesses.0.failed(&who.name);
                Err(error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")))
            }
        }
    }

    /// Run something that is slow or waits for a file lock.
    async fn apart<T: Send + 'static>(&self, work: impl FnOnce(&crate::config::Config) -> Result<T> + Send + 'static) -> Result<T> {
        let config = self.runner.config();
        tokio::task::spawn_blocking(move || work(&config)).await?
    }
}

#[derive(Deserialize)]
struct NewPassword {
    current: String,
    new: String,
}

async fn change_password(State(st): State<AppState>, Extension(who): Extension<Who>, headers: HeaderMap, Json(form): Json<NewPassword>) -> Response {
    let changed = st.own(&who, form.current, move |config, name| {
        users::set_password(config, name, &form.new)?;
        Ok(users::load(config)?.get(name).map(|u| u.stamp.clone()).unwrap_or_default())
    });
    match changed.await {
        // All sign-ins have ended, also this one: here is a new one of the same kind.
        Ok(stamp) => {
            // The stamp has ended the old ones already; this only tidies up.
            if let Err(e) = st.sessions.end(|_, s| s.name == who.name && s.stamp != stamp) {
                warn!("{e:#}");
            }
            let days = st.runner.config().web.stay_days();
            Json(json!({ "token": st.sessions.open(&who.name, &stamp, who.stay, &device(&headers), &who.from, days) })).into_response()
        }
        Err(res) => res,
    }
}

async fn offer_two_step(Extension(who): Extension<Who>) -> Response {
    answer(users::offer(&who.name))
}

#[derive(Deserialize)]
struct TwoStepForm {
    password: String,
    #[serde(default)]
    secret: String,
    #[serde(default)]
    code: String,
}

async fn enable_two_step(State(st): State<AppState>, Extension(who): Extension<Who>, Json(form): Json<TwoStepForm>) -> Response {
    match st.own(&who, form.password, move |config, name| users::enable_two_step(config, name, &form.secret, &form.code)).await {
        Ok(codes) => Json(json!({ "codes": codes })).into_response(),
        Err(res) => res,
    }
}

async fn disable_two_step(State(st): State<AppState>, Extension(who): Extension<Who>, Json(form): Json<TwoStepForm>) -> Response {
    match st.own(&who, form.password, users::disable_two_step).await {
        Ok(()) => Json(json!({})).into_response(),
        Err(res) => res,
    }
}

async fn people(State(st): State<AppState>) -> Response {
    let users = match users::load(&st.runner.config()) {
        Ok(u) => u,
        Err(e) => return internal(e),
    };
    Json(users.iter().map(|(name, u)| json!({ "name": name, "role": u.role, "two_step": u.has_two_step(), "last_seen": u.last_seen })).collect::<Vec<_>>()).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPerson {
    name: String,
    role: Role,
    password: String,
}

async fn add_person(State(st): State<AppState>, Json(form): Json<NewPerson>) -> Response {
    let detail = Detail(format!("{} as {}", form.name, form.role));
    let mut res = answer(st.apart(move |c| users::add(c, &form.name, form.role, &form.password)).await);
    res.extensions_mut().insert(detail);
    res
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonChange {
    role: Option<Role>,
    password: Option<String>,
    #[serde(default)]
    reset_two_step: bool,
}

async fn change_person(State(st): State<AppState>, Extension(who): Extension<Who>, Path(name): Path<String>, Json(form): Json<PersonChange>) -> Response {
    if who.person && who.name == name {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "change your own password on the page of your account; your role can only be changed by someone else");
    }
    let what: Vec<String> = [form.role.map(|r| format!("role {r}")), form.password.as_ref().map(|_| "new password".into()), form.reset_two_step.then(|| "two-step sign-in off".into())].into_iter().flatten().collect();
    let detail = Detail(format!("{name}: {}", what.join(", ")));
    let done = st.apart(move |c| {
        // The one that can be refused comes first.
        if let Some(p) = &form.password {
            users::set_password(c, &name, p)?;
        }
        if let Some(role) = form.role {
            users::set_role(c, &name, role)?;
        }
        if form.reset_two_step {
            users::disable_two_step(c, &name)?;
        }
        Ok(())
    });
    let mut res = answer(done.await);
    res.extensions_mut().insert(detail);
    res
}

async fn remove_person(State(st): State<AppState>, Extension(who): Extension<Who>, Path(name): Path<String>) -> Response {
    if who.person && who.name == name {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "you cannot delete yourself");
    }
    answer(st.apart(move |c| users::remove(c, &name)).await)
}

#[derive(Deserialize)]
struct Limit {
    limit: Option<usize>,
}

async fn audit_log(State(st): State<AppState>, Query(q): Query<Limit>) -> Response {
    let read = st.apart(move |c| Ok((audit::read(c, q.limit.unwrap_or(100).min(5000))?, audit::verify(c))));
    match read.await {
        Ok((entries, whole)) => Json(json!({ "entries": entries, "problem": whole.err().map(|e| format!("{e:#}")) })).into_response(),
        Err(e) => internal(e),
    }
}

impl AppState {
    /// The whole job history, parsed again only when the file has changed.
    async fn load_history(&self) -> Result<Arc<Vec<JobRun>>> {
        let (cache, config) = (self.history.clone(), self.runner.config());
        tokio::task::spawn_blocking(move || {
            let Ok(md) = std::fs::metadata(scheduler::history_path(&config)) else {
                return Ok(Default::default());
            };
            let (modified, len) = (md.modified()?, md.len());
            let mut cache = cache.lock().unwrap();
            if let Some(c) = cache.as_ref().filter(|c| c.modified == modified && c.len == len) {
                return Ok(c.runs.clone());
            }
            let runs = Arc::new(scheduler::read_history(&config, usize::MAX)?);
            *cache = Some(CachedHistory { modified, len, runs: runs.clone() });
            Ok(runs)
        })
        .await?
    }

    async fn repo(&self, name: &str) -> Result<Arc<Repo>> {
        let mut repos = self.repos.lock().await;
        if let Some(r) = repos.get(name) {
            return Ok(r.clone());
        }
        let repo = Arc::new(crate::open_repo(&self.runner.config(), name, false).await?);
        repos.insert(name.to_string(), repo.clone());
        Ok(repo)
    }

    async fn tree(&self, repo_name: &str, id: &str) -> Result<Arc<Tree>> {
        let key = (repo_name.to_string(), id.to_string());
        let mut open = self.tree.lock().await;
        if let Some((_, tree)) = open.as_ref().filter(|(k, _)| *k == key) {
            return Ok(tree.clone());
        }
        let tree = Arc::new(self.repo(repo_name).await?.load_tree(id).await?);
        *open = Some((key, tree.clone()));
        Ok(tree)
    }

    /// Only configured repositories: never let a URL point at an arbitrary local path.
    fn check_repo(&self, name: &str) -> std::result::Result<(), Response> {
        if self.runner.config().repositories.contains_key(name) {
            return Ok(());
        }
        Err(error(StatusCode::NOT_FOUND, format!("unknown repository '{name}'")))
    }
}

/// History of one job, condensed for the overview and metrics.
#[derive(Default)]
struct JobSummary<'a> {
    last: Option<&'a JobRun>,
    /// Newest run that produced a snapshot.
    last_backup: Option<&'a JobRun>,
    /// Newest last.
    recent: Vec<&'a JobRun>,
}

fn summarize(runs: &[JobRun]) -> HashMap<&str, JobSummary<'_>> {
    let mut out: HashMap<&str, JobSummary> = HashMap::new();
    for r in runs.iter().rev() {
        let s = out.entry(r.job.as_str()).or_default();
        s.last = s.last.or(Some(r));
        if r.status != Status::Failed && r.snapshot.is_some() {
            s.last_backup = s.last_backup.or(Some(r));
        }
        if s.recent.len() < RECENT_RUNS {
            s.recent.insert(0, r);
        }
    }
    out
}

#[derive(Serialize)]
struct ProgressView {
    phase: &'static str,
    files: u64,
    bytes: u64,
    uploaded_bytes: u64,
    /// Size of the previous backup, to estimate how far this one is.
    expected_bytes: Option<u64>,
}

#[derive(Serialize)]
struct JobView<'a> {
    name: &'a str,
    repository: &'a str,
    schedule: Option<&'a str>,
    next_run: Option<String>,
    /// A scheduled run did not happen, e.g. because the daemon was not running.
    missed: bool,
    /// The newest backup is older than `max_age_hours`.
    late: bool,
    sources: Vec<String>,
    copy_to: &'a [String],
    running_since: Option<DateTime<Utc>>,
    progress: Option<ProgressView>,
    last: Option<&'a JobRun>,
    last_backup: Option<&'a JobRun>,
    recent: Vec<&'a JobRun>,
    drill: DrillView<'a>,
    settings: SettingsView<'a>,
}

/// Restore drills of a job.
#[derive(Serialize)]
struct DrillView<'a> {
    last: Option<&'a JobRun>,
    running_since: Option<DateTime<Utc>>,
    next: Option<String>,
}

/// Job settings shown on the job page. Commands may contain secrets: only say they exist.
#[derive(Serialize)]
struct SettingsView<'a> {
    exclude: &'a [String],
    tags: &'a [String],
    retention: Option<&'a Retention>,
    prune: bool,
    one_file_system: bool,
    local_only: bool,
    catch_up: bool,
    retries: u32,
    retry_wait_minutes: u32,
    max_age_hours: u32,
    pre_command: bool,
    post_command: bool,
    boot_test: bool,
    /// Servers with standby copies.
    replicas: Vec<&'a str>,
}

async fn overview(State(st): State<AppState>, Extension(who): Extension<Who>) -> Response {
    let cfg = &*st.runner.config();
    let running = st.runner.running();
    let runs = match st.load_history().await {
        Ok(r) => r,
        Err(e) => return internal(e.context("reading the job history")),
    };
    let summaries = summarize(&runs);
    // A run that is only just due has not been missed.
    let grace = Local::now() - Duration::minutes(5);
    let jobs: Vec<JobView> = cfg
        .jobs
        .iter()
        .map(|(name, job)| {
            let none = JobSummary::default();
            let s = summaries.get(name.as_str()).unwrap_or(&none);
            let active = running.get(name);
            let drill = format!("{DRILL_PREFIX}{name}");
            let next_drill = job.drill_schedule.as_deref().and_then(|e| scheduler::next_run(e).ok().flatten());
            let schedule = job.schedule.as_deref().and_then(|e| scheduler::parse_schedule(e).ok());
            JobView {
                name,
                repository: &job.repository,
                schedule: job.schedule.as_deref(),
                next_run: schedule
                    .as_ref()
                    .and_then(|s| s.upcoming(Local).next())
                    .map(|t| t.to_rfc3339()),
                missed: active.is_none()
                    && schedule
                        .zip(s.last)
                        .is_some_and(|(sch, last)| scheduler::missed_run(&sch, last.started, grace)),
                late: crate::late::is_late(name, job, &runs, Utc::now()),
                sources: job
                    .sources
                    .iter()
                    .map(|p| p.display().to_string())
                    .chain(job.extras().iter().map(|e| e.label()))
                    .collect(),
                copy_to: &job.copy_to,
                running_since: active.map(|r| r.since),
                progress: active.map(|r| ProgressView {
                    phase: r.progress.phase(),
                    files: r.progress.backup.files.load(Ordering::Relaxed),
                    bytes: r.progress.backup.bytes.load(Ordering::Relaxed),
                    uploaded_bytes: r.progress.backup.uploaded_bytes.load(Ordering::Relaxed),
                    expected_bytes: s
                        .last_backup
                        .and_then(|r| r.stats.as_ref())
                        .map(|s| s.total_bytes)
                        .filter(|b| *b > 0),
                }),
                last: s.last,
                last_backup: s.last_backup,
                recent: s.recent.clone(),
                drill: DrillView {
                    last: summaries.get(drill.as_str()).and_then(|s| s.last),
                    running_since: running.get(&drill).map(|r| r.since),
                    next: next_drill.map(|t| t.to_rfc3339()),
                },
                settings: SettingsView {
                    exclude: &job.exclude,
                    tags: &job.tags,
                    retention: job.retention.as_ref().filter(|r| !r.is_empty()),
                    prune: job.prune,
                    one_file_system: job.one_file_system,
                    local_only: job.local_only,
                    catch_up: job.catch_up,
                    retries: job.retries,
                    retry_wait_minutes: job.retry_wait_minutes.unwrap_or(10),
                    max_age_hours: job.max_age_hours.unwrap_or(0),
                    pre_command: job.pre_command.is_some(),
                    post_command: job.post_command.is_some(),
                    boot_test: !job.boot_test.is_empty(),
                    replicas: job.replicate.iter().map(|r| r.server.as_str()).collect(),
                },
            }
        })
        .collect();
    let repositories: Vec<_> = cfg
        .repositories
        .iter()
        .map(|(name, r)| {
            let id = format!("{}{name}", scheduler::CHECK_PREFIX);
            let next = r.check_schedule.as_deref().and_then(|e| scheduler::next_run(e).ok().flatten());
            json!({
                "name": name,
                "backend": r.backend,
                "next_check": next.map(|t| t.to_rfc3339()),
                "checking_since": running.get(&id).map(|j| j.since),
                "last_check": summaries.get(id.as_str()).and_then(|s| s.last),
            })
        })
        .collect();
    let mut restores: Vec<_> = running
        .iter()
        .filter(|(name, _)| name.starts_with(RESTORE_PREFIX))
        .map(|(name, r)| json!({ "name": name, "running_since": r.since }))
        .collect();
    restores.extend(runs.iter().rev().filter(|r| r.job.starts_with(RESTORE_PREFIX)).take(5).map(|r| json!({ "name": r.job, "last": r })));
    let others = st.apart(|c| Ok(fleet::summary(c))).await.unwrap_or_default();
    Json(json!({
        "hostname": crate::repo::hostname(),
        "computers": others,
        // For links to this computer.
        "address": crate::https::address(cfg),
        "version": env!("CARGO_PKG_VERSION"),
        "windows": cfg!(windows),
        "now": Utc::now().to_rfc3339(),
        "jobs": jobs,
        "repositories": repositories,
        "me": { "name": who.name, "role": who.role, "person": who.person },
        "operate": who.role >= Role::Operator,
        "restoring": cfg.web.manage && who.role >= Role::Restorer,
        "manage": cfg.web.manage && who.role >= Role::Admin,
        "requests": if who.role >= Role::Admin { users::requests(cfg).map_or(0, |r| r.len()) } else { 0 },
        "restores": restores,
        "readiness": readiness::assess(cfg, &runs, Utc::now()),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<usize>,
    job: Option<String>,
    status: Option<Status>,
}

async fn history(State(st): State<AppState>, Query(q): Query<HistoryQuery>) -> Response {
    match st.load_history().await {
        Ok(runs) => {
            let newest_first: Vec<&JobRun> = runs
                .iter()
                .rev()
                .filter(|r| q.job.as_ref().is_none_or(|j| r.job == *j))
                .filter(|r| q.status.is_none_or(|s| r.status == s))
                .take(q.limit.unwrap_or(50).min(1000))
                .collect();
            Json(newest_first).into_response()
        }
        Err(e) => internal(e),
    }
}

async fn run_now(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    if !st.runner.config().jobs.contains_key(&name) {
        return error(StatusCode::NOT_FOUND, format!("unknown job '{name}'"));
    }
    start(&st, name)
}

async fn drill_now(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    if !st.runner.config().jobs.contains_key(&name) {
        return error(StatusCode::NOT_FOUND, format!("unknown job '{name}'"));
    }
    start(&st, format!("{DRILL_PREFIX}{name}"))
}

/// Clear the ransomware alarm of a snapshot, in every repository that has it.
async fn trust(State(st): State<AppState>, Path((name, id)): Path<(String, String)>) -> Response {
    if let Err(res) = st.check_snapshot(&name, &id) {
        return res;
    }
    info!("the alarm of snapshot {id} is cleared from the web dashboard");
    match crate::alarm::trust(&st.runner.config(), &id, None).await {
        Ok(cleared) => Json(json!({ "cleared": cleared })).into_response(),
        Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    }
}

/// Screens of the machines that the last boot test started.
async fn pictures(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    let config = st.runner.config();
    if !config.jobs.contains_key(&name) {
        return error(StatusCode::NOT_FOUND, "unknown job");
    }
    let mut list: Vec<_> = std::fs::read_dir(crate::drill::pictures(&config, &name))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let time: DateTime<Utc> = e.metadata().ok()?.modified().ok()?.into();
            Some(json!({ "file": file.strip_suffix(".png")?, "time": time }))
        })
        .collect();
    list.sort_by_key(|p| p["file"].to_string());
    Json(list).into_response()
}

async fn picture(State(st): State<AppState>, Path((name, file)): Path<(String, String)>) -> Response {
    let config = st.runner.config();
    let plain = file.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_%".contains(&b));
    if !config.jobs.contains_key(&name) || !plain {
        return error(StatusCode::NOT_FOUND, "unknown picture");
    }
    match std::fs::read(crate::drill::pictures(&config, &name).join(format!("{file}.png"))) {
        Ok(data) => ([(header::CONTENT_TYPE, "image/png")], data).into_response(),
        Err(_) => error(StatusCode::NOT_FOUND, "unknown picture"),
    }
}

async fn check_now(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    if let Err(res) = st.check_repo(&name) {
        return res;
    }
    start(&st, format!("{}{name}", scheduler::CHECK_PREFIX))
}

fn start(st: &AppState, name: String) -> Response {
    if *st.stopping.borrow() {
        return error(StatusCode::SERVICE_UNAVAILABLE, "cbr is shutting down");
    }
    if st.runner.running().contains_key(&name) {
        return error(StatusCode::CONFLICT, format!("job '{name}' is already running"));
    }
    info!("job '{name}': started from the web dashboard");
    let runner = st.runner.clone();
    tokio::spawn(async move {
        if let Some(run) = runner.run(&name).await {
            info!("job '{name}': finished with status {}", run.status);
        }
    });
    (StatusCode::ACCEPTED, Json(json!({ "started": true }))).into_response()
}

async fn snapshots(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    if let Err(res) = st.check_repo(&name) {
        return res;
    }
    let result = async { st.repo(&name).await?.list_snapshots().await }.await;
    match result {
        Ok(mut snaps) => {
            snaps.reverse(); // newest first
            Json(snaps).into_response()
        }
        Err(e) => {
            // The repository may have been replaced: unlock it again next time.
            st.repos.lock().await.remove(&name);
            internal(e)
        }
    }
}

#[derive(Deserialize)]
struct FilesQuery {
    /// Folder to list.
    #[serde(default)]
    path: String,
    /// Search the whole snapshot instead.
    #[serde(default)]
    q: String,
}

async fn files(
    State(st): State<AppState>,
    Path((name, id)): Path<(String, String)>,
    Query(q): Query<FilesQuery>,
) -> Response {
    if let Err(res) = st.check_repo(&name) {
        return res;
    }
    // The id becomes part of an object path.
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return error(StatusCode::BAD_REQUEST, "invalid snapshot id");
    }
    match st.tree(&name, &id).await {
        Ok(tree) => Json(match q.q.trim() {
            "" => browse::list(&tree, &q.path, MAX_ENTRIES),
            query => browse::search(&tree, query, MAX_ENTRIES),
        })
        .into_response(),
        Err(e) => {
            st.repos.lock().await.remove(&name);
            internal(e)
        }
    }
}

// ---- managing ------------------------------------------------------------

/// Settings, restores and downloads are only there when the config allows it.
async fn managers_only(State(st): State<AppState>, req: Request, next: Next) -> Response {
    // `serve` was given a token if there is one; without it anyone on this computer could come in.
    if !st.runner.config().web.manage || st.token.is_none() {
        return error(StatusCode::FORBIDDEN, "managing from the dashboard is off; run `cbr setup` on the server to switch it on");
    }
    next.run(req).await
}

/// The answer to a change: what the person filled in can be wrong, so say why.
fn answer<T: Serialize>(result: Result<T>) -> Response {
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    }
}

async fn test_storage(Json(form): Json<StorageForm>) -> Response {
    answer(setup::test_storage(&form).await)
}

async fn add_storage(State(st): State<AppState>, Json(form): Json<StorageForm>) -> Response {
    let detail = Detail(form.name().to_string());
    // In its own task: closing the page must not stop it halfway.
    let runner = st.runner.clone();
    let mut res = answer(tokio::spawn(async move { setup::add_storage(&runner, form).await }).await.unwrap_or_else(|e| Err(e.into())));
    res.extensions_mut().insert(detail);
    res
}

async fn remove_storage(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    let result = setup::remove_storage(&st.runner, &name).await;
    st.repos.lock().await.remove(&name);
    *st.tree.lock().await = None;
    answer(result)
}

async fn job_form(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    match st.runner.config().jobs.get(&name) {
        Some(job) => Json(setup::job_values(job)).into_response(),
        None => error(StatusCode::NOT_FOUND, format!("unknown job '{name}'")),
    }
}

async fn guests(Json(form): Json<GuestForm>) -> Response {
    answer(setup::guests(form).await)
}

async fn add_job(State(st): State<AppState>, Path(name): Path<String>, Json(form): Json<JobForm>) -> Response {
    answer(setup::save_job(&st.runner, &name, form, true).await)
}

async fn change_job(State(st): State<AppState>, Path(name): Path<String>, Json(form): Json<JobForm>) -> Response {
    answer(setup::save_job(&st.runner, &name, form, false).await)
}

async fn remove_job(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    answer(setup::remove_job(&st.runner, &name).await)
}

async fn alerts(State(st): State<AppState>) -> Response {
    Json(setup::alert_values(&st.runner.config())).into_response()
}

async fn save_alerts(State(st): State<AppState>, Json(form): Json<AlertForm>) -> Response {
    answer(setup::save_alerts(&st.runner, form).await)
}

async fn sign_up_settings(State(st): State<AppState>) -> Response {
    Json(setup::sign_up_values(&st.runner.config())).into_response()
}

async fn save_sign_up(State(st): State<AppState>, Json(form): Json<setup::SignUpForm>) -> Response {
    answer(setup::save_sign_up(&st.runner, form).await)
}

/// Send a test message everywhere that is configured.
async fn test_alerts(State(st): State<AppState>) -> Response {
    let config = st.runner.config();
    let mut run = JobRun::new(&config, "test");
    run.messages.push("This is a test from the cbr dashboard. Nothing is wrong.".into());
    let result = async {
        if config.email.is_none() && config.general.webhook_url.is_none() {
            bail!("nothing is set up yet");
        }
        if let Some(url) = &config.general.webhook_url {
            notify::webhook(url, &run).await.context("the webhook did not work")?;
        }
        if config.email.is_some() {
            notify::send_report(&config).await?;
        }
        Ok(())
    };
    answer(result.await)
}

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

async fn folders(Query(q): Query<PathQuery>) -> Response {
    answer(tokio::task::spawn_blocking(move || setup::folders(&q.path)).await.unwrap_or_else(|e| Err(e.into())))
}

#[derive(Deserialize)]
struct RestoreForm {
    repository: String,
    snapshot: String,
    /// Paths in the snapshot. Empty = all.
    #[serde(default)]
    paths: Vec<String>,
    target: std::path::PathBuf,
}

/// Restore into a new or empty folder, so that nothing can be overwritten.
async fn restore_now(st: State<AppState>, form: Json<RestoreForm>) -> Response {
    let what = match form.paths.as_slice() {
        [] => "everything".into(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} and {} more", rest.len()),
    };
    let detail = Detail(format!("{what} from backup {} in {} into {}", form.snapshot.chars().take(8).collect::<String>(), form.repository, form.target.display()));
    let mut res = start_restore(st, form).await;
    res.extensions_mut().insert(detail);
    res
}

async fn start_restore(State(st): State<AppState>, Json(form): Json<RestoreForm>) -> Response {
    if let Err(res) = st.check_repo(&form.repository) {
        return res;
    }
    if *st.stopping.borrow() {
        return error(StatusCode::SERVICE_UNAVAILABLE, "cbr is shutting down");
    }
    let prepared = async {
        if !form.target.is_absolute() {
            bail!("give the full path of the folder to restore into");
        }
        match std::fs::read_dir(&form.target) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    bail!("{} is not empty. Choose a new folder, so that nothing is overwritten", form.target.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot use {}", form.target.display())),
        }
        let repo = st.repo(&form.repository).await?;
        let id = repo.resolve_snapshot_id(&form.snapshot).await?;
        let snap = repo.find_snapshot(&id, None).await?;
        let include: Vec<String> = form.paths.iter().map(|p| globset::escape(p)).collect();
        let (files, size) = restore::selection(&*st.tree(&form.repository, &id).await?, &include)?;
        if let Some(free) = form.target.ancestors().find(|p| p.is_dir()).and_then(crate::drill::free_space) {
            if free < size {
                bail!("not enough space there: {files} files need {}, free is {}", human(size), human(free));
            }
        }
        Ok((repo, id, snap, include))
    };
    let (repo, id, snap, include) = match prepared.await {
        Ok(p) => p,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    };
    let name = format!("{RESTORE_PREFIX}{} from {}", if snap.job.is_empty() { &id[..8] } else { &snap.job }, snap.time.with_timezone(&Local).format("%Y-%m-%d %H:%M"));
    if st.runner.running().contains_key(&name) {
        return error(StatusCode::CONFLICT, "this backup is being restored already");
    }
    info!("'{name}': started from the web dashboard into {}", form.target.display());
    let (runner, config) = (st.runner.clone(), st.runner.config());
    let job = name.clone();
    tokio::spawn(async move {
        let title = job.clone();
        runner
            .run_with(&job, |progress| async move {
                progress.enter("restore");
                let mut run = JobRun::new(&config, &title);
                run.repository = form.repository;
                let target = form.target.display().to_string();
                let options = RestoreOptions { target: form.target, include, verify: true, ..Default::default() };
                match restore::restore(&repo, &id, &options).await {
                    Ok(s) => {
                        run.messages.push(format!("{} files ({}) restored and verified in {target}", s.files, human(s.bytes)));
                        if s.errors > 0 {
                            run.warn(format!("{} items could not be restored", s.errors));
                        }
                    }
                    Err(e) => {
                        run.status = Status::Failed;
                        run.messages.push(format!("{e:#}"));
                    }
                }
                run.finished = Utc::now();
                scheduler::finish_run(&config, &run).await;
                Some(run)
            })
            .await;
    });
    (StatusCode::ACCEPTED, Json(json!({ "started": name }))).into_response()
}

fn human(n: u64) -> String {
    humansize::format_size(n, humansize::BINARY)
}

/// One file of a snapshot.
async fn download(State(st): State<AppState>, Path((name, id)): Path<(String, String)>, Query(q): Query<PathQuery>) -> Response {
    if let Err(res) = st.check_repo(&name) {
        return res;
    }
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return error(StatusCode::BAD_REQUEST, "invalid snapshot id");
    }
    let opened = async { Ok::<_, anyhow::Error>((st.repo(&name).await?, st.tree(&name, &id).await?)) };
    let (repo, tree) = match opened.await {
        Ok(o) => o,
        Err(e) => return internal(e),
    };
    let Some(node) = tree.nodes.iter().find(|n| n.path == q.path && n.kind == NodeKind::File) else {
        return error(StatusCode::NOT_FOUND, "there is no such file in this snapshot");
    };
    let size = node.size;
    let chunks = futures::stream::iter(node.chunks.clone()).map(move |id| {
        let repo = repo.clone();
        async move { repo.get_chunk(&id).await }
    });
    let body = axum::body::Body::from_stream(chunks.buffered(4));
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
        (header::CONTENT_LENGTH, size.to_string()),
        (header::CONTENT_DISPOSITION, "attachment".to_string()),
    ];
    (headers, body).into_response()
}

// ---- machines in a backup ------------------------------------------------

#[derive(Deserialize)]
struct MachineQuery {
    #[serde(default)]
    machine: String,
    #[serde(default)]
    path: String,
}

impl AppState {
    async fn saved(&self, name: &str, id: &str, machine: &str) -> Result<(Arc<Tree>, Saved)> {
        let tree = self.tree(name, id).await?;
        let saved = guest::saved(&tree).into_iter().find(|s| s.path == machine).context("this backup has no such machine")?;
        Ok((tree, saved))
    }

    async fn volumes(&self, name: &str, id: &str, machine: &str) -> Result<Arc<Vec<Volume>>> {
        let key = (name.to_string(), id.to_string(), machine.to_string());
        let mut open = self.machine.lock().await;
        if let Some((_, v)) = open.as_ref().filter(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let (tree, saved) = self.saved(name, id, machine).await?;
        let disks = guest::open_disks(&self.repo(name).await?, &tree, &saved).await?;
        let volumes = Arc::new(tokio::task::spawn_blocking(move || guest::volumes(&disks)).await??);
        *open = Some((key, volumes.clone()));
        Ok(volumes)
    }

    fn check_snapshot(&self, name: &str, id: &str) -> std::result::Result<(), Response> {
        self.check_repo(name)?;
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(error(StatusCode::BAD_REQUEST, "invalid snapshot id"));
        }
        Ok(())
    }
}

async fn machines(State(st): State<AppState>, Path((name, id)): Path<(String, String)>) -> Response {
    if let Err(res) = st.check_snapshot(&name, &id) {
        return res;
    }
    let config = st.runner.config();
    answer(st.tree(&name, &id).await.map(|t| {
        let all = guest::saved(&t).into_iter().map(|mut s| {
            // Without the settings of the server there is no password for it.
            s.restorable &= config.vsphere_of(&s).is_some();
            s
        });
        all.collect::<Vec<_>>()
    }))
}

/// The volumes of a machine, or a folder in one of them.
async fn machine_files(State(st): State<AppState>, Path((name, id)): Path<(String, String)>, Query(q): Query<MachineQuery>) -> Response {
    if let Err(res) = st.check_snapshot(&name, &id) {
        return res;
    }
    let work = async {
        let volumes = st.volumes(&name, &id, &q.machine).await?;
        if q.path.is_empty() {
            let list = volumes.iter().map(|v| json!({ "name": v.name, "size": v.size, "about": v.about, "readable": v.readable() }));
            return Ok(json!({ "volumes": list.collect::<Vec<_>>() }));
        }
        let mut entries = tokio::task::spawn_blocking(move || guest::list(&volumes, &q.path)).await??;
        let total = entries.len();
        entries.truncate(5000);
        Ok(json!({ "entries": entries, "total": total }))
    };
    answer(work.await)
}

/// Passes what is written on to a response.
struct ToBody(tokio::sync::mpsc::Sender<std::io::Result<axum::body::Bytes>>);

impl std::io::Write for ToBody {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.blocking_send(Ok(data.to_vec().into())).map_err(|_| std::io::Error::other("the browser left"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn machine_download(State(st): State<AppState>, Path((name, id)): Path<(String, String)>, Query(q): Query<MachineQuery>) -> Response {
    if let Err(res) = st.check_snapshot(&name, &id) {
        return res;
    }
    let volumes = match st.volumes(&name, &id, &q.machine).await {
        Ok(v) => v,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        if let Err(e) = guest::read(&volumes, &q.path, &mut ToBody(tx.clone())) {
            let _ = tx.blocking_send(Err(std::io::Error::other(format!("{e:#}"))));
        }
    });
    // Wait for the first piece, so that a file that cannot be read gets a proper answer.
    let first = match rx.recv().await {
        Some(Err(e)) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        first => first,
    };
    let rest = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) });
    let body = axum::body::Body::from_stream(futures::stream::iter(first).chain(rest));
    let headers = [(header::CONTENT_TYPE, "application/octet-stream"), (header::CONTENT_DISPOSITION, "attachment")];
    (headers, body).into_response()
}

/// Where a machine can be restored to.
async fn machine_places(State(st): State<AppState>, Path((name, id)): Path<(String, String)>, Query(q): Query<MachineQuery>) -> Response {
    if let Err(res) = st.check_snapshot(&name, &id) {
        return res;
    }
    let work = async {
        let (_, saved) = st.saved(&name, &id, &q.machine).await?;
        let login = st.runner.config().vsphere_of(&saved).context("the server of this machine is not in the settings any more")?.login();
        crate::vsphere::places(&login).await
    };
    answer(work.await)
}

#[derive(Deserialize)]
struct RestoreMachineForm {
    repository: String,
    snapshot: String,
    machine: String,
    name: String,
    #[serde(flatten)]
    place: crate::vsphere::Place,
}

/// Create a VMware machine from its backup. It is a new one; no existing machine is changed.
async fn restore_machine(st: State<AppState>, form: Json<RestoreMachineForm>) -> Response {
    let detail = Detail(format!("{} from backup {} in {} as {}", form.machine, form.snapshot.chars().take(8).collect::<String>(), form.repository, form.name));
    let mut res = start_machine_restore(st, form).await;
    res.extensions_mut().insert(detail);
    res
}

async fn start_machine_restore(State(st): State<AppState>, Json(form): Json<RestoreMachineForm>) -> Response {
    if let Err(res) = st.check_snapshot(&form.repository, &form.snapshot) {
        return res;
    }
    if *st.stopping.borrow() {
        return error(StatusCode::SERVICE_UNAVAILABLE, "cbr is shutting down");
    }
    let prepared = async {
        let (tree, saved) = st.saved(&form.repository, &form.snapshot, &form.machine).await?;
        if !saved.complete || !saved.restorable {
            bail!("this backup of {} cannot be restored as a machine", saved.name);
        }
        if form.name.trim().is_empty() {
            bail!("give the new machine a name");
        }
        let login = st.runner.config().vsphere_of(&saved).context("the server of this machine is not in the settings any more")?.login();
        Ok((st.repo(&form.repository).await?, tree, saved, login))
    };
    let (repo, tree, saved, login) = match prepared.await {
        Ok(p) => p,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    };
    let job = format!("{RESTORE_PREFIX}{} as {}", saved.name, form.name.trim());
    if st.runner.running().contains_key(&job) {
        return error(StatusCode::CONFLICT, "this machine is being restored already");
    }
    info!("'{job}': started from the web dashboard");
    let (runner, config, title) = (st.runner.clone(), st.runner.config(), job.clone());
    tokio::spawn(async move {
        let name = title.clone();
        runner
            .run_with(&title, |progress| async move {
                progress.enter("restore");
                let mut run = JobRun::new(&config, &name);
                run.repository = form.repository;
                match crate::vsphere::restore(&repo, &tree, &saved, &login, &form.name, &form.place).await {
                    Ok(()) => run.messages.push(format!("created on {}, switched off. Do not start it in the network of the old machine while that runs", login.server)),
                    Err(e) => {
                        run.status = Status::Failed;
                        run.messages.push(format!("{e:#}"));
                    }
                }
                run.finished = Utc::now();
                scheduler::finish_run(&config, &run).await;
                Some(run)
            })
            .await;
    });
    (StatusCode::ACCEPTED, Json(json!({ "started": job }))).into_response()
}

/// Prometheus text format.
async fn metrics(State(st): State<AppState>) -> Response {
    let runs = match st.load_history().await {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let cfg = &*st.runner.config();
    let mut names: Vec<String> = cfg.jobs.keys().cloned().collect();
    names.extend(cfg.jobs.keys().map(|j| format!("{DRILL_PREFIX}{j}")));
    names.extend(cfg.repositories.keys().map(|r| format!("{}{r}", scheduler::CHECK_PREFIX)));
    let running = st.runner.running();
    let mut body = render_metrics(names.iter(), &runs, |j| running.contains_key(j));
    body += &st.apart(|c| Ok(fleet::metrics(c))).await.unwrap_or_default();
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], body).into_response()
}

fn render_metrics<'a>(
    jobs: impl Iterator<Item = &'a String> + Clone,
    runs: &[JobRun],
    running: impl Fn(&str) -> bool,
) -> String {
    let summaries = summarize(runs);
    let last = |j: &str| summaries.get(j).and_then(|s| s.last);
    let last_backup = |j: &str| summaries.get(j).and_then(|s| s.last_backup);
    type Value<'v> = Box<dyn Fn(&str) -> Option<f64> + 'v>;
    let series: [(&str, &str, Value); 6] = [
        ("cbr_job_running", "Whether the job is running now", Box::new(|j| Some(f64::from(running(j))))),
        (
            "cbr_job_last_status",
            "Result of the last run: 0 success, 1 warning, 2 failed",
            Box::new(|j| last(j).map(|r| f64::from(r.status as u8))),
        ),
        (
            "cbr_job_last_run_timestamp_seconds",
            "When the last run finished",
            Box::new(|j| last(j).map(|r| r.finished.timestamp() as f64)),
        ),
        (
            "cbr_job_last_backup_timestamp_seconds",
            "When the last run that produced a snapshot finished",
            Box::new(|j| last_backup(j).map(|r| r.finished.timestamp() as f64)),
        ),
        (
            "cbr_job_last_duration_seconds",
            "Duration of the last run",
            Box::new(|j| last(j).map(|r| (r.finished - r.started).num_milliseconds() as f64 / 1000.0)),
        ),
        (
            "cbr_job_protected_bytes",
            "Size of the files in the newest snapshot",
            Box::new(|j| last_backup(j)?.stats.as_ref().map(|s| s.total_bytes as f64)),
        ),
    ];
    let mut out = String::new();
    for (name, help, value) in &series {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
        for job in jobs.clone() {
            if let Some(v) = value(job) {
                let label = job.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
                let _ = writeln!(out, "{name}{{job=\"{label}\"}} {v}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_compare() {
        assert!(users::same(b"abc", b"abc"));
        assert!(!users::same(b"abc", b"abd"));
        assert!(!users::same(b"abc", b"abcd"));
    }

    #[test]
    fn devices_have_names() {
        let name = |agent: &str| device(&HeaderMap::from_iter([(header::USER_AGENT, agent.parse().unwrap())]));
        assert_eq!(name("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36 Edg/140.0.0.0"), "Edge on Windows");
        assert_eq!(name("Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Mobile Safari/537.36"), "Chrome on Android");
        assert_eq!(name("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1"), "Safari on iPhone");
        assert_eq!(name("Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0"), "Firefox on Linux");
        assert_eq!(name("curl/8.5.0"), "Another program");
        assert_eq!(device(&HeaderMap::new()), "Another program");
    }

    #[tokio::test]
    async fn refuses_public_bind_without_token() {
        assert!(bind("0.0.0.0:0", false).await.is_err());
        assert!(bind("127.0.0.1:0", false).await.is_ok());
    }

    #[test]
    fn metrics_format() {
        let run: JobRun = serde_json::from_value(json!({
            "job": "a\"b", "hostname": "h", "status": "failed", "repository": "r",
            "started": "2026-01-01T00:00:00Z", "finished": "2026-01-01T00:00:02.5Z",
            "snapshot": null, "stats": null, "forgotten_snapshots": 0, "pruned_chunks": 0,
            "copied": [], "messages": []
        }))
        .unwrap();
        let jobs = ["a\"b".to_string(), "never".to_string()];
        let text = render_metrics(jobs.iter(), &[run], |_| false);
        assert!(text.contains("cbr_job_last_status{job=\"a\\\"b\"} 2\n"), "{text}");
        assert!(text.contains("cbr_job_last_duration_seconds{job=\"a\\\"b\"} 2.5\n"));
        assert!(text.contains("cbr_job_running{job=\"never\"} 0\n"));
        assert!(!text.contains("cbr_job_last_backup_timestamp_seconds{"));
    }
}

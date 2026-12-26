//! Web dashboard: job status, history, snapshot browser and "run now", served by `cbr daemon`.

use crate::browse;
use crate::config::Retention;
use crate::drill::DRILL_PREFIX;
use crate::model::Tree;
use crate::readiness;
use crate::repo::Repo;
use crate::scheduler::{self, JobRun, JobRunner, Status};
use anyhow::{bail, Context, Result};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Local, Utc};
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
    /// Host header values accepted when no token is set (DNS-rebinding protection).
    allowed_hosts: Arc<Vec<String>>,
    /// Unlocked repositories: deriving the key from the password is slow on purpose.
    repos: Arc<tokio::sync::Mutex<HashMap<String, Arc<Repo>>>>,
    /// The file listing being browsed, by (repository, snapshot id).
    tree: Arc<tokio::sync::Mutex<Option<OpenTree>>>,
    history: Arc<Mutex<Option<CachedHistory>>>,
    stopping: watch::Receiver<bool>,
}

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

pub async fn serve(
    listener: TcpListener,
    runner: Arc<JobRunner>,
    token: Option<String>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let addr = listener.local_addr()?;
    let allowed_hosts = vec![
        addr.to_string(),
        format!("localhost:{}", addr.port()),
        format!("127.0.0.1:{}", addr.port()),
        format!("[::1]:{}", addr.port()),
    ];
    let state = AppState {
        runner,
        token,
        allowed_hosts: Arc::new(allowed_hosts),
        repos: Default::default(),
        tree: Default::default(),
        history: Default::default(),
        stopping: stop.clone(),
    };
    let protected = Router::new()
        .route("/api/overview", get(overview))
        .route("/api/history", get(history))
        .route("/api/jobs/{name}/run", post(run_now))
        .route("/api/jobs/{name}/drill", post(drill_now))
        .route("/api/repositories/{name}/check", post(check_now))
        .route("/api/repositories/{name}/snapshots", get(snapshots))
        .route("/api/repositories/{name}/snapshots/{id}/files", get(files))
        .route("/metrics", get(metrics))
        .route_layer(middleware::from_fn_with_state(state.clone(), guard));
    let app = Router::new()
        .route("/", get(|| async { asset("text/html; charset=utf-8", INDEX_HTML) }))
        .route("/style.css", get(|| async { asset("text/css; charset=utf-8", STYLE_CSS) }))
        .route("/app.js", get(|| async { asset("text/javascript; charset=utf-8", APP_JS) }))
        .route("/healthz", get(|| async { Json(json!({ "status": "ok" })) }))
        .merge(protected)
        .layer(middleware::map_response(security_headers))
        .with_state(state);
    info!("web dashboard listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = stop.changed().await;
        })
        .await?;
    Ok(())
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

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn internal(e: anyhow::Error) -> Response {
    warn!("dashboard request failed: {e:#}");
    error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

/// Authentication and request-forgery protection for every API route.
async fn guard(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    match &st.token {
        Some(token) => {
            let presented = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "));
            if !presented.is_some_and(|p| constant_time_eq(p.as_bytes(), token.as_bytes())) {
                if presented.is_some() {
                    warn!("dashboard request with a wrong token");
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                return error(StatusCode::UNAUTHORIZED, "missing or invalid token");
            }
        }
        None => {
            let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            if !st.allowed_hosts.iter().any(|h| h == host) {
                return error(
                    StatusCode::FORBIDDEN,
                    "unexpected Host header; set a [web] token to use another host name",
                );
            }
        }
    }
    // A custom header cannot be sent cross-site without a CORS preflight,
    // which this server never approves: blocks drive-by "run job" requests.
    if req.method() == axum::http::Method::POST && !headers.contains_key("x-cbr") {
        return error(StatusCode::FORBIDDEN, "missing X-CBR header");
    }
    next.run(req).await
}

impl AppState {
    /// The whole job history, parsed again only when the file has changed.
    async fn load_history(&self) -> Result<Arc<Vec<JobRun>>> {
        let (cache, runner) = (self.history.clone(), self.runner.clone());
        tokio::task::spawn_blocking(move || {
            let Ok(md) = std::fs::metadata(scheduler::history_path(&runner.config)) else {
                return Ok(Default::default());
            };
            let (modified, len) = (md.modified()?, md.len());
            let mut cache = cache.lock().unwrap();
            if let Some(c) = cache.as_ref().filter(|c| c.modified == modified && c.len == len) {
                return Ok(c.runs.clone());
            }
            let runs = Arc::new(scheduler::read_history(&runner.config, usize::MAX)?);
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
        let repo = Arc::new(crate::open_repo(&self.runner.config, name, false).await?);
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
        if self.runner.config.repositories.contains_key(name) {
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
    catch_up: bool,
    pre_command: bool,
    post_command: bool,
}

async fn overview(State(st): State<AppState>) -> Response {
    let cfg = &st.runner.config;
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
                    catch_up: job.catch_up,
                    pre_command: job.pre_command.is_some(),
                    post_command: job.post_command.is_some(),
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
    Json(json!({
        "hostname": crate::repo::hostname(),
        "version": env!("CARGO_PKG_VERSION"),
        "windows": cfg!(windows),
        "now": Utc::now().to_rfc3339(),
        "jobs": jobs,
        "repositories": repositories,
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
    if !st.runner.config.jobs.contains_key(&name) {
        return error(StatusCode::NOT_FOUND, format!("unknown job '{name}'"));
    }
    start(&st, name)
}

async fn drill_now(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    if !st.runner.config.jobs.contains_key(&name) {
        return error(StatusCode::NOT_FOUND, format!("unknown job '{name}'"));
    }
    start(&st, format!("{DRILL_PREFIX}{name}"))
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

/// Prometheus text format.
async fn metrics(State(st): State<AppState>) -> Response {
    let runs = match st.load_history().await {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let cfg = &st.runner.config;
    let mut names: Vec<String> = cfg.jobs.keys().cloned().collect();
    names.extend(cfg.jobs.keys().map(|j| format!("{DRILL_PREFIX}{j}")));
    names.extend(cfg.repositories.keys().map(|r| format!("{}{r}", scheduler::CHECK_PREFIX)));
    let running = st.runner.running();
    let body = render_metrics(names.iter(), &runs, |j| running.contains_key(j));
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
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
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

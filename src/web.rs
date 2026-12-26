//! Web dashboard: job status, history, snapshots and "run now", served by `cbr daemon`.

use crate::scheduler::{self, JobRunner};
use anyhow::{bail, Context, Result};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};

const INDEX_HTML: &str = include_str!("web/index.html");

#[derive(Clone)]
struct AppState {
    runner: Arc<JobRunner>,
    token: Option<String>,
    /// Host header values accepted when no token is set (DNS-rebinding protection).
    allowed_hosts: Arc<Vec<String>>,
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
    };
    let api = Router::new()
        .route("/api/overview", get(overview))
        .route("/api/history", get(history))
        .route("/api/jobs/{name}/run", post(run_now))
        .route("/api/repositories/{name}/snapshots", get(snapshots))
        .route_layer(middleware::from_fn_with_state(state.clone(), guard));
    let app = Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .merge(api)
        .with_state(state);
    info!("web dashboard listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = stop.changed().await;
        })
        .await?;
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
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
                return error(StatusCode::UNAUTHORIZED, "missing or invalid token");
            }
        }
        None => {
            let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            if !st.allowed_hosts.iter().any(|h| h == host) {
                return error(StatusCode::FORBIDDEN, "unexpected Host header");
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

#[derive(Serialize)]
struct JobView {
    name: String,
    repository: String,
    schedule: Option<String>,
    next_run: Option<String>,
    sources: Vec<String>,
    copy_to: Vec<String>,
    running_since: Option<String>,
    last: Option<scheduler::JobRun>,
}

async fn overview(State(st): State<AppState>, _headers: HeaderMap) -> Response {
    let cfg = &st.runner.config;
    let running = st.runner.running();
    let mut last: HashMap<String, scheduler::JobRun> = HashMap::new();
    match scheduler::read_history(cfg, 5000) {
        Ok(runs) => {
            for r in runs {
                last.insert(r.job.clone(), r);
            }
        }
        Err(e) => warn!("reading history: {e:#}"),
    }
    let jobs: Vec<JobView> = cfg
        .jobs
        .iter()
        .map(|(name, job)| JobView {
            name: name.clone(),
            repository: job.repository.clone(),
            schedule: job.schedule.clone(),
            next_run: job
                .schedule
                .as_deref()
                .and_then(|s| scheduler::next_run(s).ok().flatten())
                .map(|t| t.to_rfc3339()),
            sources: job.sources.iter().map(|p| p.display().to_string()).collect(),
            copy_to: job.copy_to.clone(),
            running_since: running.get(name).map(|t| t.to_rfc3339()),
            last: last.remove(name),
        })
        .collect();
    let repositories: Vec<_> = cfg
        .repositories
        .iter()
        .map(|(name, r)| json!({ "name": name, "backend": r.backend }))
        .collect();
    Json(json!({
        "hostname": crate::repo::hostname(),
        "version": env!("CARGO_PKG_VERSION"),
        "now": chrono::Utc::now().to_rfc3339(),
        "jobs": jobs,
        "repositories": repositories,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<usize>,
}

async fn history(State(st): State<AppState>, Query(q): Query<HistoryQuery>) -> Response {
    match scheduler::read_history(&st.runner.config, q.limit.unwrap_or(50).min(1000)) {
        Ok(mut runs) => {
            runs.reverse(); // newest first
            Json(runs).into_response()
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

async fn run_now(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    if !st.runner.config.jobs.contains_key(&name) {
        return error(StatusCode::NOT_FOUND, format!("unknown job '{name}'"));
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
    let cfg = &st.runner.config;
    // Only configured repositories: never let a URL point at an arbitrary local path.
    if !cfg.repositories.contains_key(&name) {
        return error(StatusCode::NOT_FOUND, format!("unknown repository '{name}'"));
    }
    let result = async {
        let repo = crate::open_repo(cfg, &name, false).await?;
        let mut snaps = repo.list_snapshots().await?;
        snaps.reverse(); // newest first
        anyhow::Ok(snaps)
    }
    .await;
    match result {
        Ok(snaps) => Json(snaps).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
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
}

//! The dashboard's HTTP interface: authentication, forgery protection and data.

use cron_backup_recovery::config::{Config, JobConfig, RepoConfig};
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::scheduler::JobRunner;
use cron_backup_recovery::{storage, web};
use reqwest::StatusCode;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::watch;

struct Server {
    base: String,
    http: reqwest::Client,
    _stop: watch::Sender<bool>,
    _tmp: tempfile::TempDir,
}

async fn start(token: Option<&str>) -> Server {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("docs")).unwrap();
    std::fs::write(src.join("docs/report.txt"), "hello").unwrap();
    let rc = RepoConfig {
        backend: "fs".into(),
        options: BTreeMap::from([("root".into(), tmp.path().join("repo").display().to_string())]),
        ..Default::default()
    };
    Repo::init("r", storage::build_operator(&rc).unwrap(), None, 2).await.unwrap();
    let mut config = Config::default();
    config.general.state_dir = tmp.path().join("state");
    config.repositories.insert("r".into(), rc);
    config.jobs.insert(
        "j".into(),
        JobConfig {
            repository: "r".into(),
            sources: vec![src],
            post_command: Some("echo secret-in-command".into()),
            ..Default::default()
        },
    );
    let (stop, stopped) = watch::channel(false);
    let listener = web::bind("127.0.0.1:0", false).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let runner = JobRunner::new(Arc::new(config));
    tokio::spawn(web::serve(listener, runner, token.map(Into::into), stopped));
    Server { base, http: reqwest::Client::new(), _stop: stop, _tmp: tmp }
}

impl Server {
    async fn json(&self, path: &str) -> Value {
        let res = self.http.get(format!("{}{path}", self.base)).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        res.json().await.unwrap()
    }

    async fn status(&self, path: &str) -> StatusCode {
        self.http.get(format!("{}{path}", self.base)).send().await.unwrap().status()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn run_a_job_and_browse_its_snapshot() {
    let s = start(None).await;
    let run = format!("{}/api/jobs/j/run", s.base);
    assert_eq!(s.http.post(&run).send().await.unwrap().status(), StatusCode::FORBIDDEN, "needs X-CBR");
    let res = s.http.post(&run).header("X-CBR", "1").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let mut job = Value::Null;
    for _ in 0..100 {
        job = s.json("/api/overview").await["jobs"][0].clone();
        if !job["last"].is_null() && job["running_since"].is_null() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(job["last"]["status"], "success", "{job}");
    assert_eq!(job["recent"].as_array().unwrap().len(), 1);
    assert_eq!(job["settings"]["post_command"], true);
    assert!(!job.to_string().contains("secret-in-command"), "commands may hold secrets");

    assert_eq!(s.json("/api/history?status=success&job=j").await.as_array().unwrap().len(), 1);
    assert!(s.json("/api/history?status=failed").await.as_array().unwrap().is_empty());

    let snaps = s.json("/api/repositories/r/snapshots").await;
    let files = format!("/api/repositories/r/snapshots/{}/files", snaps[0]["id"].as_str().unwrap());
    let hit = s.json(&format!("{files}?q=REPORT")).await;
    assert_eq!((&hit["total"], &hit["entries"][0]["size"]), (&1.into(), &5.into()));
    assert_eq!(s.json(&files).await["entries"][0]["kind"], "dir");

    assert_eq!(s.status("/api/repositories/r/snapshots/..%2F..%2Fconfig/files").await, StatusCode::BAD_REQUEST);
    let check = |repo: &str| s.http.post(format!("{}/api/repositories/{repo}/check", s.base)).header("X-CBR", "1").send();
    assert_eq!(check("r").await.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(check("nope").await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(s.status("/api/repositories/%2Ftmp/snapshots").await, StatusCode::NOT_FOUND);
    let drill = |job: &str| s.http.post(format!("{}/api/jobs/{job}/drill", s.base)).header("X-CBR", "1").send();
    assert_eq!(drill("j").await.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(drill("nope").await.unwrap().status(), StatusCode::NOT_FOUND);
    let mut overview = Value::Null;
    for _ in 0..100 {
        overview = s.json("/api/overview").await;
        if !overview["jobs"][0]["drill"]["last"].is_null() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(overview["jobs"][0]["drill"]["last"]["status"], "success", "{overview}");
    assert_eq!(overview["readiness"].as_array().unwrap().iter().find(|f| f["id"] == "drills").unwrap()["level"], "ok");
    let metrics = s.http.get(format!("{}/metrics", s.base)).send().await.unwrap().text().await.unwrap();
    assert!(metrics.contains("cbr_job_last_status{job=\"j\"} 0\n"), "{metrics}");
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_are_protected() {
    let open = start(None).await;
    let foreign = open.http.get(format!("{}/api/overview", open.base)).header("Host", "evil.example");
    assert_eq!(foreign.send().await.unwrap().status(), StatusCode::FORBIDDEN);

    let s = start(Some("sesame-sesame-sesame")).await;
    for path in ["/api/overview", "/api/history", "/metrics", "/api/repositories/r/snapshots"] {
        assert_eq!(s.status(path).await, StatusCode::UNAUTHORIZED, "{path}");
    }
    let overview = || s.http.get(format!("{}/api/overview", s.base));
    assert_eq!(overview().bearer_auth("wrong").send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(overview().bearer_auth("sesame-sesame-sesame").send().await.unwrap().status(), StatusCode::OK);

    // public, but without any data
    for path in ["/", "/app.js", "/style.css", "/healthz"] {
        let res = s.http.get(format!("{}{path}", s.base)).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        assert!(res.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'none'"));
        assert_eq!(res.headers()["x-frame-options"], "DENY");
    }
}

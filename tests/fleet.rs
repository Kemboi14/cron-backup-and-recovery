//! Computers that report to a central one, over an encrypted connection.

use cron_backup_recovery::config::{Config, JobConfig, RepoConfig};
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::scheduler::JobRunner;
use cron_backup_recovery::{fleet, https, storage, web};
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const TOKEN: &str = "sesame-sesame-sesame";

/// A computer with one job.
async fn computer(dir: &Path) -> Config {
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("report.txt"), "hello").unwrap();
    let rc = RepoConfig {
        backend: "fs".into(),
        options: BTreeMap::from([("root".into(), dir.join("repo").display().to_string())]),
        ..Default::default()
    };
    Repo::init("r", storage::build_operator(&rc).unwrap(), None, 2).await.unwrap();
    let mut config = Config::default();
    config.general.state_dir = dir.join("state");
    config.repositories.insert("r".into(), rc);
    config.jobs.insert("docs".into(), JobConfig { repository: "r".into(), sources: vec![src], ..Default::default() });
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_joins_reports_and_starts_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let mut central = Config::default();
    central.general.state_dir = tmp.path().join("central");
    central.web.https_listen = Some("127.0.0.1:0".into());
    central.web.manage = true;
    let identity = https::identity(&central).unwrap();
    let (_, print) = fleet::door(&central).unwrap().unwrap();
    let print = print.unwrap();
    let (_stop, stopped) = watch::channel(false);
    let dashboard = web::Dashboard::new(JobRunner::new(Arc::new(central)), Some(TOKEN.into()), stopped.clone());
    let (plain, secure) = (web::bind("127.0.0.1:0", true).await.unwrap(), web::bind("127.0.0.1:0", true).await.unwrap());
    let (base, address) = (format!("http://{}", plain.local_addr().unwrap()), format!("https://localhost:{}/", secure.local_addr().unwrap().port()));
    tokio::spawn(dashboard.clone().http(plain));
    tokio::spawn(async move { dashboard.https(secure, &identity).await });
    let http = reqwest::Client::new();
    let get = |path: &'static str| http.get(format!("{base}{path}")).bearer_auth(TOKEN).send();
    let post = |path: String, body: Value| http.post(format!("{base}{path}")).bearer_auth(TOKEN).header("X-CBR", "1").json(&body).send();

    assert_eq!(http.get(format!("{base}/api/computers")).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let made: Value = post("/api/setup/computers".into(), json!({ "count": 2 })).await.unwrap().json().await.unwrap();
    assert_eq!(made["print"], print.as_str());
    let code = made["code"].as_str().unwrap();

    let config = Arc::new(computer(&tmp.path().join("one")).await);
    let other = "00".repeat(32);
    assert!(fleet::join(&config, &fleet::link(&address, code, Some(&other)), true).await.is_err(), "another certificate");
    assert!(fleet::join(&config, &fleet::link(&address, code, None), true).await.is_err(), "a certificate that nobody vouches for");
    assert!(fleet::join(&config, &fleet::link(&address, "WRONG", Some(&print)), true).await.unwrap_err().to_string().contains("has ended"));
    let link = fleet::link(&address, code, Some(&print));
    fleet::join(&config, &link, true).await.unwrap();

    // The real thing: the daemon's part reports by itself and takes orders.
    let runner = JobRunner::new(config.clone());
    tokio::spawn(fleet::run(runner.clone(), stopped));
    let state = |wanted: &'static str| {
        let get = &get;
        async move {
            for _ in 0..300 {
                let all: Value = get("/api/computers").await.unwrap().json().await.unwrap();
                if all[0]["state"] == wanted && !all[0]["report"].is_null() {
                    return all[0].clone();
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            panic!("never {wanted}");
        }
    };
    let c = state("never").await;
    assert_eq!(c["report"]["jobs"][0]["name"], "docs");
    let run = format!("/api/computers/{}/jobs", c["id"].as_str().unwrap());
    assert_eq!(post(format!("{run}/nope/run"), json!({})).await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(post(format!("{run}/docs/run"), json!({})).await.unwrap().status(), StatusCode::ACCEPTED);
    // Its next report is a minute away; do not wait for that here.
    let central = fleet::central(&config).unwrap().unwrap();
    let start = fleet::tell(&central, fleet::report(&config, &[], &Default::default())).await.unwrap();
    assert_eq!(start.into_iter().collect::<Vec<_>>(), ["docs"]);
    assert_eq!(runner.run("docs").await.unwrap().status, cron_backup_recovery::scheduler::Status::Success);
    // Told at once, because something finished. The backup is on the same disk, which is a warning.
    let c = state("warning").await;
    assert_eq!(c["report"]["jobs"][0]["status"], "success");

    let overview: Value = get("/api/overview").await.unwrap().json().await.unwrap();
    assert_eq!(overview["computers"], json!({ "count": 1, "bad": 0 }));
    assert!(get("/metrics").await.unwrap().text().await.unwrap().contains("cbr_computer_failures{computer="));

    // Someone who only wants to be watched is not told to start anything.
    let shy = computer(&tmp.path().join("two")).await;
    let to = fleet::join(&shy, &link, false).await.unwrap();
    assert_ne!(to.name, central.name, "each has its own name");
    fleet::tell(&to, fleet::report(&shy, &[], &Default::default())).await.unwrap();
    let all: Value = get("/api/computers").await.unwrap().json().await.unwrap();
    let shy_id = all.as_array().unwrap().iter().find(|c| c["name"] == to.name.as_str()).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(post(format!("/api/computers/{shy_id}/jobs/docs/run"), json!({})).await.unwrap().status(), StatusCode::CONFLICT);
    assert!(fleet::join(&shy, &link, false).await.is_err(), "the link was for two");

    // Removed: its key is worth nothing, also as a sign-in.
    let gone = http.delete(format!("{base}/api/setup/computers/{shy_id}")).bearer_auth(TOKEN).header("X-CBR", "1").send().await.unwrap();
    assert_eq!(gone.status(), StatusCode::OK);
    assert!(fleet::tell(&to, Default::default()).await.unwrap_err().to_string().contains("removed"));
    let saved: Value = serde_json::from_slice(&std::fs::read(shy.general.state_dir.join("central.json")).unwrap()).unwrap();
    let res = http.get(format!("{base}/api/overview")).bearer_auth(saved["key"].as_str().unwrap()).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(fleet::leave(&shy).unwrap());
    assert!(!fleet::leave(&shy).unwrap());

    let log = std::fs::read_to_string(tmp.path().join("central/audit.jsonl")).unwrap();
    for what in ["make a link for other computers", "join as a computer", "start a backup on another computer", "remove a computer"] {
        assert!(log.contains(what), "{what}: {log}");
    }
    assert!(!log.contains(code), "the log has no secrets");
}

//! The dashboard's HTTP interface: authentication, forgery protection and data.

use cron_backup_recovery::config::{Config, JobConfig, RepoConfig};
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::scheduler::JobRunner;
use cron_backup_recovery::{storage, web};
use reqwest::StatusCode;
use serde_json::{json, Value};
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
    start_with(token, |_| {}).await
}

async fn start_with(token: Option<&str>, change: impl FnOnce(&mut Config)) -> Server {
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
    change(&mut config);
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
    for _ in 0..1200 {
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
    for _ in 0..1200 {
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

/// People with roles, two-step sign-in and the audit log.
struct Person<'a> {
    s: &'a Server,
    token: String,
}

impl Person<'_> {
    async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let mut req = self.s.http.request(method.parse().unwrap(), format!("{}/api/{path}", self.s.base)).bearer_auth(&self.token).header("X-CBR", "1");
        if !body.is_null() {
            req = req.json(&body);
        }
        let res = req.send().await.unwrap();
        (res.status(), res.json().await.unwrap_or(Value::Null))
    }
}

async fn sign_in(s: &Server, body: Value) -> (StatusCode, Value) {
    let res = s.http.post(format!("{}/api/login", s.base)).header("X-CBR", "1").json(&body).send().await.unwrap();
    (res.status(), res.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn people_do_only_what_their_role_allows() {
    const TOKEN: &str = "sesame-sesame-sesame";
    let s = start_with(Some(TOKEN), |c| {
        c.web.manage = true;
        c.web.token = Some(TOKEN.into());
    })
    .await;
    let owner = Person { s: &s, token: TOKEN.into() };
    assert_eq!(s.json("/api/login").await["users"], false);
    let password = "correct horse";
    for role in ["viewer", "operator", "restorer", "admin"] {
        let (status, v) = owner.call("POST", "users", json!({ "name": role, "role": role, "password": password })).await;
        assert_eq!(status, StatusCode::OK, "{v}");
    }
    assert_eq!(owner.call("POST", "users", json!({ "name": "x", "role": "admin", "password": "short" })).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(s.json("/api/login").await["users"], true);

    // What each may do. A 404 or 422 means: allowed, but there is no such thing.
    let snap = "0".repeat(64);
    let doors = [
        ("GET", "overview".to_string(), Value::Null, 0),
        ("GET", "history".into(), Value::Null, 0),
        ("GET", "account".into(), Value::Null, 0),
        ("POST", "jobs/nope/run".into(), Value::Null, 1),
        ("POST", "jobs/nope/drill".into(), Value::Null, 1),
        ("POST", "repositories/nope/check".into(), Value::Null, 1),
        ("GET", format!("repositories/nope/snapshots/{snap}/download?path=/x"), Value::Null, 2),
        ("GET", format!("repositories/nope/snapshots/{snap}/machines"), Value::Null, 2),
        ("GET", "setup/folders?path=/".into(), Value::Null, 2),
        ("POST", "restore".into(), json!({ "repository": "nope", "snapshot": snap, "target": "/nope" }), 2),
        ("POST", format!("repositories/nope/snapshots/{snap}/trust"), Value::Null, 3),
        ("DELETE", "setup/jobs/nope".into(), Value::Null, 3),
        ("GET", "setup/alerts".into(), Value::Null, 3),
        ("GET", "users".into(), Value::Null, 3),
        ("DELETE", "users/nope".into(), Value::Null, 3),
        ("GET", "audit".into(), Value::Null, 3),
    ];
    for (rank, role) in ["viewer", "operator", "restorer", "admin"].iter().enumerate() {
        let (status, v) = sign_in(&s, json!({ "user": role, "password": password })).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let p = Person { s: &s, token: v["token"].as_str().unwrap().into() };
        for (method, path, body, needed) in &doors {
            let status = p.call(method, path, body.clone()).await.0;
            assert_eq!(status == StatusCode::FORBIDDEN, rank < *needed, "{role} {method} {path}: {status}");
        }
        let o = p.call("GET", "overview", Value::Null).await.1;
        assert_eq!((o["operate"].as_bool(), o["restoring"].as_bool(), o["manage"].as_bool()), (Some(rank > 0), Some(rank > 1), Some(rank > 2)));
        assert_eq!(p.call("POST", "logout", Value::Null).await.0, StatusCode::OK);
        assert_eq!(p.call("GET", "overview", Value::Null).await.0, StatusCode::UNAUTHORIZED);
    }

    // A changed role counts at once, a new password ends every sign-in, nobody promotes themselves.
    let at = &s;
    let enter = |user: &'static str| async move { Person { s: at, token: sign_in(at, json!({ "user": user, "password": password })).await.1["token"].as_str().unwrap().into() } };
    let (ann, admin) = (enter("operator").await, enter("admin").await);
    assert_eq!(admin.call("PUT", "users/operator", json!({ "role": "viewer" })).await.0, StatusCode::OK);
    assert_eq!(ann.call("POST", "jobs/nope/run", Value::Null).await.0, StatusCode::FORBIDDEN);
    assert_eq!(admin.call("DELETE", "users/admin", Value::Null).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(ann.call("PUT", "account/password", json!({ "current": "wrong", "new": "battery staple" })).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, v) = ann.call("PUT", "account/password", json!({ "current": password, "new": "battery staple" })).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(ann.call("GET", "overview", Value::Null).await.0, StatusCode::UNAUTHORIZED);
    let ann = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    assert_eq!(ann.call("GET", "overview", Value::Null).await.0, StatusCode::OK);
    assert_eq!(admin.call("DELETE", "users/operator", Value::Null).await.0, StatusCode::OK);
    assert_eq!(ann.call("GET", "overview", Value::Null).await.0, StatusCode::UNAUTHORIZED);

    // Guessing is stopped, also for names that do not exist; the token still opens the door.
    for user in ["viewer", "nobody"] {
        let mut last = StatusCode::OK;
        for _ in 0..6 {
            last = sign_in(&s, json!({ "user": user, "password": "wrong wrong" })).await.0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(sign_in(&s, json!({ "user": "viewer", "password": password })).await.0, StatusCode::TOO_MANY_REQUESTS);
    let bare = s.http.post(format!("{}/api/login", s.base)).json(&json!({ "user": "a", "password": "b" })).send().await.unwrap();
    assert_eq!(bare.status(), StatusCode::FORBIDDEN, "needs X-CBR");

    let log = owner.call("GET", "audit?limit=500", Value::Null).await.1;
    assert!(log["problem"].is_null(), "{log}");
    let has = |who: &str, action: &str, target: &str, ok: bool| {
        log["entries"].as_array().unwrap().iter().any(|e| e["who"] == who && e["action"] == action && e["target"].as_str().unwrap_or("").contains(target) && e["ok"] == ok)
    };
    assert!(has("access token", "add a user", "viewer as viewer", true));
    assert!(has("viewer", "start a backup", "nope", false));
    assert!(has("admin", "change a user", "operator: role viewer", true));
    assert!(has("operator", "change the own password", "", true));
    assert!(has("nobody", "sign in", "too often", false));
    assert!(has("viewer", "restore files", "", false));
    assert!(has("admin", "restore files", "everything from backup 00000000 in nope into /nope", false), "{log}");
    assert!(has("restorer", "download a file", "/x from backup 00000000 in nope", false));
    let text = log.to_string();
    assert!(!text.contains(password) && !text.contains(TOKEN));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_step_sign_in_can_be_required() {
    // No token at all: only people can come in.
    let s = start_with(None, |c| {
        c.web.require_two_step = true;
        cron_backup_recovery::users::add(c, "ann", cron_backup_recovery::users::Role::Operator, "correct horse").unwrap();
    })
    .await;
    assert_eq!(s.status("/api/overview").await, StatusCode::UNAUTHORIZED);
    let token = sign_in(&s, json!({ "user": "ann", "password": "correct horse" })).await.1["token"].as_str().unwrap().to_string();
    let ann = Person { s: &s, token };
    let (status, v) = ann.call("GET", "overview", Value::Null).await;
    assert_eq!((status, &v["needs_two_step"]), (StatusCode::FORBIDDEN, &true.into()));
    let offer = ann.call("POST", "account/two-step", Value::Null).await.1;
    assert!(offer["picture"].as_array().unwrap().len() > 20);
    let wrong = json!({ "password": "correct horse", "secret": offer["secret"], "code": "12" });
    assert_eq!(ann.call("PUT", "account/two-step", wrong).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(ann.call("GET", "account", Value::Null).await.1["two_step"], false);
    assert_eq!(ann.call("GET", "metrics", Value::Null).await.0, StatusCode::NOT_FOUND);
}

/// Staying signed in, and the list of the own devices.
#[tokio::test(flavor = "multi_thread")]
async fn people_see_and_end_their_sign_ins() {
    let s = start_with(None, |c| {
        for name in ["ann", "bob"] {
            cron_backup_recovery::users::add(c, name, cron_backup_recovery::users::Role::Viewer, "correct horse").unwrap();
        }
    })
    .await;
    assert_eq!(s.json("/api/login").await["stay_days"], 30);
    let at = &s;
    let enter = |user: &'static str, stay: bool| async move {
        let (status, v) = sign_in(at, json!({ "user": user, "password": "correct horse", "stay": stay })).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        Person { s: at, token: v["token"].as_str().unwrap().into() }
    };
    let (home, work, phone, bob) = (enter("ann", true).await, enter("ann", false).await, enter("ann", true).await, enter("bob", true).await);
    let list = home.call("GET", "account/sessions", Value::Null).await.1;
    let list = list.as_array().unwrap();
    assert_eq!((list.len(), list.iter().filter(|d| d["current"] == true).count(), list.iter().filter(|d| d["stay"] == true).count()), (3, 1, 2));
    assert!(!json!(list).to_string().contains(&home.token));

    // One device; nobody can end those of someone else.
    let of_work = work.call("GET", "account/sessions", Value::Null).await.1;
    let id = of_work.as_array().unwrap().iter().find(|d| d["current"] == true).unwrap()["id"].as_str().unwrap().to_string();
    let path = format!("account/sessions/{id}");
    assert_eq!(bob.call("DELETE", &path, Value::Null).await.0, StatusCode::NOT_FOUND);
    assert_eq!(work.call("GET", "overview", Value::Null).await.0, StatusCode::OK);
    assert_eq!(home.call("DELETE", &path, Value::Null).await.0, StatusCode::OK);
    assert_eq!(work.call("GET", "overview", Value::Null).await.0, StatusCode::UNAUTHORIZED);

    // All others.
    assert_eq!(home.call("DELETE", "account/sessions", Value::Null).await.1["ended"], 1);
    assert_eq!(phone.call("GET", "overview", Value::Null).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(bob.call("GET", "overview", Value::Null).await.0, StatusCode::OK);

    // A new password ends them all and keeps the choice to stay.
    let (status, v) = home.call("PUT", "account/password", json!({ "current": "correct horse", "new": "battery staple" })).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(home.call("GET", "overview", Value::Null).await.0, StatusCode::UNAUTHORIZED);
    let home = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    let list = home.call("GET", "account/sessions", Value::Null).await.1;
    assert_eq!((list.as_array().unwrap().len(), &list[0]["stay"]), (1, &true.into()));
    let saved = || std::fs::read_to_string(s._tmp.path().join("state/sessions.json")).unwrap();
    assert!(saved().contains("\"ann\"") && !saved().contains(&home.token));
    assert_eq!(home.call("POST", "logout", Value::Null).await.0, StatusCode::OK);
    assert!(!saved().contains("\"ann\"") && saved().contains("\"bob\""));
}

/// On this computer a password is enough, as long as there is only one person.
#[tokio::test(flavor = "multi_thread")]
async fn a_password_is_enough_for_the_only_person() {
    const TOKEN: &str = "sesame-sesame-sesame";
    let s = start_with(Some(TOKEN), |c| c.web.token = Some(TOKEN.into())).await;
    let sign_up = |body: Value| s.http.post(format!("{}/api/signup", s.base)).header("X-CBR", "1").json(&body).send();
    assert_eq!(s.json("/api/login").await["alone"], false);
    assert_eq!(sign_in(&s, json!({ "password": "correct horse" })).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(sign_up(json!({ "password": "correct horse" })).await.unwrap().status(), StatusCode::FORBIDDEN, "still needs the token");
    let made = sign_up(json!({ "password": "correct horse", "token": TOKEN })).await.unwrap();
    assert_eq!(made.status(), StatusCode::OK);

    assert_eq!(s.json("/api/login").await["alone"], true);
    assert_eq!(sign_in(&s, json!({ "password": "wrong horse" })).await.0, StatusCode::UNAUTHORIZED);
    let (status, v) = sign_in(&s, json!({ "user": "", "password": "correct horse" })).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let admin = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    let me = admin.call("GET", "account", Value::Null).await.1;
    assert_eq!((&me["name"], &me["role"]), (&"admin".into(), &"admin".into()));

    // Not under another address, such as that of a proxy.
    let there = |r: reqwest::RequestBuilder| r.header("Host", "backup.example").header("X-CBR", "1").send();
    let ways: Value = there(s.http.get(format!("{}/api/login", s.base))).await.unwrap().json().await.unwrap();
    assert_eq!(ways["alone"], false);
    let form = json!({ "password": "correct horse" });
    assert_eq!(there(s.http.post(format!("{}/api/login", s.base)).json(&form)).await.unwrap().status(), StatusCode::UNAUTHORIZED);

    // With two people it must be clear who it is.
    assert_eq!(sign_up(json!({ "user": "bob", "password": "battery staple" })).await.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(s.json("/api/login").await["alone"], true, "bob is not in yet");
    let approve = s.http.post(format!("{}/api/requests/bob", s.base)).header("X-CBR", "1").bearer_auth(TOKEN).json(&json!({ "role": "viewer" })).send().await.unwrap();
    // Approving needs `manage`, which is off here.
    assert_eq!(approve.status(), StatusCode::FORBIDDEN);
}

/// The first account with the access token, all others with approval.
#[tokio::test(flavor = "multi_thread")]
async fn people_can_sign_up() {
    const TOKEN: &str = "sesame-sesame-sesame";
    let s = start_with(Some(TOKEN), |c| {
        c.web.manage = true;
        c.web.token = Some(TOKEN.into());
    })
    .await;
    let at = &s;
    let post = |body: Value| async move {
        let res = at.http.post(format!("{}/api/signup", at.base)).header("X-CBR", "1").json(&body).send().await.unwrap();
        (res.status(), res.json::<Value>().await.unwrap_or(Value::Null))
    };
    let ways = s.json("/api/login").await;
    assert_eq!((&ways["first"], &ways["sign_up"]), (&true.into(), &false.into()));
    let new = |user: &str, token: Option<&str>| json!({ "user": user, "password": "correct horse", "token": token });
    assert_eq!(post(new("ann", None)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(post(new("ann", Some("wrong"))).await.0, StatusCode::UNAUTHORIZED);
    let (status, v) = post(new("ann", Some(TOKEN))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let ann = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    assert_eq!(ann.call("GET", "account", Value::Null).await.1["role"], "admin");
    assert_eq!(post(new("eve", Some(TOKEN))).await.0, StatusCode::UNPROCESSABLE_ENTITY, "only once");
    let ways = s.json("/api/login").await;
    assert_eq!((&ways["first"], &ways["sign_up"]), (&false.into(), &true.into()));

    // The same answer whether the name is free or not.
    let (first, taken) = (post(new("bob", None)).await, post(new("ann", None)).await);
    assert_eq!(first.0, StatusCode::ACCEPTED);
    assert_eq!(first, taken);
    let role = json!({ "user": "mallory", "password": "correct horse", "role": "admin" });
    assert_eq!(post(role).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, v) = sign_in(&s, json!({ "user": "bob", "password": "correct horse" })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(v["token"].is_null() && v["error"].as_str().unwrap().contains("approved"));

    let list = ann.call("GET", "requests", Value::Null).await.1;
    assert_eq!((list.as_array().unwrap().len(), &list[0]["name"]), (1, &"bob".into()));
    assert_eq!(ann.call("GET", "overview", Value::Null).await.1["requests"], 1);
    assert_eq!(ann.call("POST", "requests/bob", json!({ "role": "viewer" })).await.0, StatusCode::OK);
    let (status, v) = sign_in(&s, json!({ "user": "bob", "password": "correct horse" })).await;
    assert_eq!(status, StatusCode::OK);
    let bob = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    post(new("eve", None)).await;
    assert_eq!(bob.call("GET", "requests", Value::Null).await.0, StatusCode::FORBIDDEN);
    assert_eq!(bob.call("POST", "requests/eve", json!({ "role": "admin" })).await.0, StatusCode::FORBIDDEN);
    assert_eq!(bob.call("GET", "overview", Value::Null).await.1["requests"], 0);
    assert_eq!(ann.call("DELETE", "requests/eve", Value::Null).await.0, StatusCode::OK);
    assert_eq!(sign_in(&s, json!({ "user": "eve", "password": "correct horse" })).await.0, StatusCode::UNAUTHORIZED);

    let mut last = StatusCode::OK;
    for i in 0..10 {
        last = post(new(&format!("many{i}"), None)).await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    let log = ann.call("GET", "audit?limit=500", Value::Null).await.1.to_string();
    assert!(log.contains("create the first account") && log.contains("ask for an account") && log.contains("bob as viewer"));
    assert!(!log.contains("correct horse"));
}

/// A link makes one account, with the role that the administrator chose. Also without requests.
#[tokio::test(flavor = "multi_thread")]
async fn people_can_be_invited() {
    use cron_backup_recovery::users::{add, Role};
    const TOKEN: &str = "sesame-sesame-sesame";
    let s = start_with(Some(TOKEN), |c| {
        c.web.manage = true;
        c.web.token = Some(TOKEN.into());
        c.web.sign_up = Some(false);
        add(c, "ann", Role::Admin, "correct horse").unwrap();
        add(c, "vic", Role::Restorer, "correct horse").unwrap();
    })
    .await;
    let at = &s;
    let enter = |user: &'static str| async move { Person { s: at, token: sign_in(at, json!({ "user": user, "password": "correct horse" })).await.1["token"].as_str().unwrap().into() } };
    let (ann, vic) = (enter("ann").await, enter("vic").await);
    let join = |user: &'static str, code: String| async move {
        let body = json!({ "user": user, "password": "correct horse", "invite": code, "stay": true });
        let res = at.http.post(format!("{}/api/signup", at.base)).header("X-CBR", "1").json(&body).send().await.unwrap();
        (res.status(), res.json::<Value>().await.unwrap_or(Value::Null))
    };
    assert_eq!(vic.call("POST", "invites", json!({ "role": "viewer" })).await.0, StatusCode::FORBIDDEN);
    assert_eq!(vic.call("GET", "invites", Value::Null).await.0, StatusCode::FORBIDDEN);
    let (status, v) = ann.call("POST", "invites", json!({ "role": "operator" })).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let code = v["code"].as_str().unwrap().to_string();
    let list = ann.call("GET", "invites", Value::Null).await.1;
    assert_eq!((&list[0]["role"], &list[0]["by"]), (&"operator".into(), &"ann".into()));
    assert!(!list.to_string().contains(&code));

    assert_eq!(join("bob", "WRONG".into()).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(join("ann", code.clone()).await.0, StatusCode::UNPROCESSABLE_ENTITY, "the name is taken");
    let (status, v) = join("bob", code.clone()).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let bob = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    assert_eq!(bob.call("GET", "account", Value::Null).await.1["role"], "operator");
    assert_eq!(join("eve", code.clone()).await.0, StatusCode::UNAUTHORIZED, "works once");

    let next = ann.call("POST", "invites", json!({ "role": "admin" })).await.1["code"].as_str().unwrap().to_string();
    let id = ann.call("GET", "invites", Value::Null).await.1[0]["id"].as_str().unwrap().to_string();
    assert_eq!(ann.call("DELETE", &format!("invites/{id}"), Value::Null).await.0, StatusCode::OK);
    assert_eq!(join("eve", next.clone()).await.0, StatusCode::UNAUTHORIZED);
    let log = ann.call("GET", "audit?limit=500", Value::Null).await.1.to_string();
    assert!(log.contains("join by invitation") && log.contains("as operator, invited by ann") && log.contains("take an invitation back"));
    assert!(!log.contains(&code) && !log.contains(&next));
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_up_can_be_switched_off() {
    let s = start_with(None, |c| {
        c.web.sign_up = Some(false);
        cron_backup_recovery::users::add(c, "ann", cron_backup_recovery::users::Role::Viewer, "correct horse").unwrap();
    })
    .await;
    assert_eq!(s.json("/api/login").await["sign_up"], false);
    let res = s.http.post(format!("{}/api/signup", s.base)).header("X-CBR", "1").json(&json!({ "user": "bob", "password": "correct horse" })).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread")]
async fn staying_signed_in_can_be_switched_off() {
    let s = start_with(None, |c| {
        c.web.stay_signed_in_days = Some(0);
        cron_backup_recovery::users::add(c, "ann", cron_backup_recovery::users::Role::Viewer, "correct horse").unwrap();
    })
    .await;
    assert_eq!(s.json("/api/login").await["stay_days"], 0);
    let v = sign_in(&s, json!({ "user": "ann", "password": "correct horse", "stay": true })).await.1;
    let ann = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    assert_eq!(ann.call("GET", "account/sessions", Value::Null).await.1[0]["stay"], false);
    assert!(!s._tmp.path().join("state/sessions.json").exists());
}

/// The encrypted address: always with a sign-in, and shared with the other one.
#[tokio::test(flavor = "multi_thread")]
async fn over_https() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.general.state_dir = tmp.path().join("state");
    let identity = cron_backup_recovery::https::identity(&config).unwrap();
    cron_backup_recovery::users::add(&config, "ann", cron_backup_recovery::users::Role::Admin, "correct horse").unwrap();
    let certificate = std::fs::read(tmp.path().join("state/https/own.pem")).unwrap();
    let (stop, stopped) = watch::channel(false);
    let dashboard = web::Dashboard::new(JobRunner::new(Arc::new(config)), None, stopped);
    let (plain, secure) = (web::bind("127.0.0.1:0", true).await.unwrap(), web::bind("127.0.0.1:0", true).await.unwrap());
    let (http_base, port) = (format!("http://{}", plain.local_addr().unwrap()), secure.local_addr().unwrap().port());
    tokio::spawn(dashboard.clone().http(plain));
    let serving = tokio::spawn(async move { dashboard.https(secure, &identity).await });

    // Someone who connects and says nothing holds nobody up.
    let _silent = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let base = format!("https://localhost:{port}");
    assert!(reqwest::get(format!("{base}/healthz")).await.is_err(), "an unknown certificate");
    let http = reqwest::Client::builder().add_root_certificate(reqwest::Certificate::from_pem(&certificate).unwrap()).build().unwrap();
    assert_eq!(http.get(format!("{base}/healthz")).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(http.get(format!("{base}/api/overview")).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let form = json!({ "user": "ann", "password": "correct horse" });
    let res = http.post(format!("{base}/api/login")).header("X-CBR", "1").json(&form).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let token = res.json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
    for base in [&base, &http_base] {
        let res = http.get(format!("{base}/api/audit")).bearer_auth(&token).send().await.unwrap();
        // Managing needs an access token in the settings; what counts here is that the sign-in works.
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(http.get(format!("{base}/api/overview")).bearer_auth(&token).send().await.unwrap().status(), StatusCode::OK);
    }
    let log = std::fs::read_to_string(tmp.path().join("state/audit.jsonl")).unwrap();
    assert!(log.contains("\"from\":\"127.0.0.1\""), "{log}");
    drop(http);
    stop.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), serving).await.expect("stops").unwrap().unwrap();
}

/// Takes mails and hands them over one by one.
async fn mails() -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"220 test\r\n").await.unwrap();
            let (mut all, mut data) = (String::new(), false);
            while let Ok(Some(line)) = lines.next_line().await {
                all += &format!("{line}\n");
                let reply: &[u8] = match (data, line.as_str()) {
                    (true, ".") => {
                        data = false;
                        let _ = tell.send(std::mem::take(&mut all));
                        b"250 ok\r\n"
                    }
                    (true, _) => continue,
                    (_, "DATA") => { data = true; b"354 go\r\n" }
                    _ => b"250 ok\r\n",
                };
                if write.write_all(reply).await.is_err() {
                    break;
                }
            }
        }
    });
    (port, told)
}

/// People with an address at the domain prove it with a code; nobody else gets in.
#[tokio::test(flavor = "multi_thread")]
async fn a_domain_lets_its_people_in() {
    use cron_backup_recovery::users::{add, Role};
    let (port, mut inbox) = mails().await;
    let s = start_with(None, |c| {
        c.web.sign_up_domains = vec!["Example.com".into()];
        c.web.sign_up_role = Some(Role::Operator);
        let email = format!("server = \"127.0.0.1\"\nport = {port}\nsecurity = \"none\"\nfrom = \"cbr@example.com\"\nto = [\"boss@example.com\"]");
        c.email = Some(toml::from_str(&email).unwrap());
        add(c, "ann@example.com", Role::Admin, "correct horse").unwrap();
    })
    .await;
    let at = &s;
    let post = |user: &'static str, password: &'static str, code: Option<String>| async move {
        let form = json!({ "user": user, "password": password, "code": code });
        let res = at.http.post(format!("{}/api/signup", at.base)).header("X-CBR", "1").json(&form).send().await.unwrap();
        (res.status(), res.json::<Value>().await.unwrap_or(Value::Null))
    };
    let code_in = |mail: &str| mail.lines().find_map(|l| l.strip_prefix("    ").map(|c| c.trim().to_string())).expect("a code");
    assert_eq!(s.json("/api/login").await["domains"], json!(["example.com"]));

    for wrong in ["eve", "eve@evil.org", "eve@example.com.evil.org", "eve@evilexample.com"] {
        assert_eq!(post(wrong, "correct horse", None).await.0, StatusCode::FORBIDDEN, "{wrong}");
    }
    // Eve knows Bob's address but not his mail. Her password must not become his.
    let (status, v) = post("Bob@Example.com", "password of eve", None).await;
    assert_eq!((status, &v["code_sent"]), (StatusCode::ACCEPTED, &true.into()), "{v}");
    let first = inbox.recv().await.unwrap();
    assert!(first.contains("RCPT TO:<bob@example.com>") && !first.contains("boss@"), "{first}");
    assert_eq!(post("bob@example.com", "password of eve", Some("00000000".into())).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(post("cat@example.com", "password of eve", Some(code_in(&first))).await.0, StatusCode::UNAUTHORIZED, "of someone else");
    let (status, v) = post("bob@example.com", "correct horse", Some(code_in(&first))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let bob = Person { s: &s, token: v["token"].as_str().unwrap().into() };
    let account = bob.call("GET", "account", Value::Null).await.1;
    assert_eq!((&account["name"], &account["role"]), (&"bob@example.com".into(), &"operator".into()));
    assert_eq!(sign_in(&s, json!({ "user": "bob@example.com", "password": "password of eve" })).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(sign_in(&s, json!({ "user": "BOB@example.com", "password": "correct horse" })).await.0, StatusCode::OK);

    // The answer does not tell that Ann has an account, but her mail does.
    let (status, v) = post("ann@example.com", "password of eve", None).await;
    assert_eq!((status, &v["code_sent"]), (StatusCode::ACCEPTED, &true.into()));
    let mail = inbox.recv().await.unwrap();
    assert!(mail.contains("You have one already") && !mail.contains("Your code"), "{mail}");
    assert_eq!(sign_in(&s, json!({ "user": "ann@example.com", "password": "correct horse" })).await.0, StatusCode::OK);
}

//! Managing cbr from the dashboard: settings, restores, downloads and alerts.

use cron_backup_recovery::config::Config;
use cron_backup_recovery::scheduler::JobRunner;
use cron_backup_recovery::{setup, web};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;

struct Server {
    base: String,
    token: String,
    file: PathBuf,
    http: reqwest::Client,
    _stop: watch::Sender<bool>,
    tmp: tempfile::TempDir,
}

async fn start() -> Server {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("cbr.toml");
    std::fs::write(&file, format!("# my comment\n[general]\nstate_dir = '{}'\n", tmp.path().join("state").display())).unwrap();
    let (_, token) = setup::prepare(&file).unwrap();
    let (stop, stopped) = watch::channel(false);
    let listener = web::bind("127.0.0.1:0", true).await.unwrap();
    let base = format!("http://{}/api/", listener.local_addr().unwrap());
    let runner = JobRunner::new(Arc::new(Config::load(&file).unwrap()));
    tokio::spawn(web::serve(listener, runner, Some(token.clone()), stopped));
    Server { base, token, file, http: reqwest::Client::new(), _stop: stop, tmp }
}

impl Server {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(&self.token).header("X-CBR", "1");
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.unwrap();
        (res.status(), res.json().await.unwrap_or(Value::Null))
    }

    async fn ok(&self, method: Method, path: &str, body: Option<Value>) -> Value {
        let (status, v) = self.call(method, path, body).await;
        assert!(status.is_success(), "{path}: {status} {v}");
        v
    }

    async fn refused(&self, method: Method, path: &str, body: Value) -> String {
        let before = std::fs::read_to_string(&self.file).unwrap();
        let (status, v) = self.call(method, path, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {v}");
        assert_eq!(std::fs::read_to_string(&self.file).unwrap(), before, "nothing may change");
        v["error"].as_str().unwrap_or_default().to_string()
    }

    async fn until(&self, what: impl Fn(&Value) -> bool) -> Value {
        let mut o = Value::Null;
        for _ in 0..200 {
            o = self.ok(Method::GET, "overview", None).await;
            if what(&o) {
                return o;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("gave up waiting: {o}");
    }

    fn dir(&self, name: &str) -> String {
        self.tmp.path().join(name).display().to_string()
    }

    fn config(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir).into_iter().flatten().filter(|e| e.file_type().is_file()).map(|e| e.path().to_path_buf()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn from_nothing_to_a_restored_file() {
    let s = start().await;
    let src = s.tmp.path().join("src");
    std::fs::create_dir_all(src.join("a [1]")).unwrap();
    std::fs::write(src.join("a [1]/file.txt"), "precious").unwrap();
    std::fs::write(src.join("other.txt"), "other").unwrap();

    // storage
    let form = json!({ "name": "main", "provider": "fs", "values": { "root": s.dir("repo") } });
    assert_eq!(s.ok(Method::POST, "setup/storage/test", Some(form.clone())).await["existing"], false);
    let added = s.ok(Method::POST, "setup/storage", Some(form.clone())).await;
    let password = added["new_password"].as_str().unwrap().to_string();
    assert!(!s.config().contains(&password), "secrets stay out of the config file");
    assert!(s.config().contains("# my comment"));
    assert!(s.refused(Method::POST, "setup/storage", form).await.contains("already"));
    let again = |name: &str, password: Option<&str>| json!({ "name": name, "provider": "fs", "values": { "root": s.dir("repo") }, "password": password });
    assert!(s.refused(Method::POST, "setup/storage", again("two", None)).await.contains("password"));
    s.refused(Method::POST, "setup/storage", again("two", Some("wrong"))).await;
    assert_eq!(s.ok(Method::POST, "setup/storage", Some(again("two", Some(&password)))).await["existing"], true);
    for (name, root) in [("../x", s.dir("y")), ("x", "relative".into()), ("x", "${file:/etc/passwd}".into())] {
        s.refused(Method::POST, "setup/storage", json!({ "name": name, "provider": "fs", "values": { "root": root } })).await;
    }
    s.refused(Method::POST, "setup/storage", json!({ "name": "z", "provider": "sftp", "values": { "endpoint": "ssh://h", "root": "/x", "ssh_args": "-oProxyCommand=touch /tmp/x" } })).await;

    // job, used at once without a restart
    let job = |schedule: &str| json!({ "repository": "main", "sources": [src], "schedule": schedule, "retention": { "keep_daily": 7 }, "catch_up": true,
        "databases": [{ "type": "postgresql", "database": "shop", "password": "db-secret" }] });
    assert!(s.refused(Method::POST, "setup/jobs/docs", job("nonsense")).await.contains("schedule"));
    s.refused(Method::POST, "setup/jobs/check:x", job("@daily")).await;
    let mut command = job("@daily");
    command["databases"][0] = json!({ "type": "command", "command": "id" });
    s.refused(Method::POST, "setup/jobs/docs", command).await;
    s.ok(Method::POST, "setup/jobs/docs", Some(job("@daily"))).await;
    assert!(!s.config().contains("db-secret"));
    let values = s.ok(Method::GET, "setup/jobs/docs", None).await;
    assert!(!values.to_string().contains("secret"), "{values}");
    assert_eq!(values["databases"][0]["keep"], 0);
    // settings that the form does not know stay
    std::fs::write(&s.file, s.config().replace("[jobs.docs]\n", "[jobs.docs]\npost_command = 'exit 0' # mine\n")).unwrap();
    let mut change = job("0 3 * * *");
    change["databases"] = json!([{ "keep": 0 }]);
    s.ok(Method::PUT, "setup/jobs/docs", Some(change.clone())).await;
    assert!(s.config().contains("post_command = 'exit 0' # mine") && s.config().contains("database = \"shop\""), "{}", s.config());
    change["databases"] = json!([]);
    s.ok(Method::PUT, "setup/jobs/docs", Some(change)).await;
    assert!(!s.config().contains("shop"));
    assert!(s.call(Method::DELETE, "setup/storage/main", None).await.1["error"].as_str().unwrap().contains("docs"));

    // virtual machines
    let mut vms = job("@daily");
    vms["databases"] = json!([]);
    vms["guests"] = json!([{ "type": "vsphere", "server": "127.0.0.1:1", "user": "me", "password": "vm-secret", "machines": ["web01"] }, { "type": "proxmox" }]);
    s.ok(Method::PUT, "setup/jobs/docs", Some(vms.clone())).await;
    assert!(!s.config().contains("vm-secret") && s.config().contains("[[jobs.docs.proxmox]]"), "{}", s.config());
    let values = s.ok(Method::GET, "setup/jobs/docs", None).await;
    assert!(values["guests"][0]["label"].as_str().unwrap().contains("web01") && !values.to_string().contains("secret"), "{values}");
    vms["guests"] = json!([{ "type": "vsphere", "keep": 0 }]);
    s.ok(Method::PUT, "setup/jobs/docs", Some(vms.clone())).await;
    assert!(s.config().contains("web01") && !s.config().contains("proxmox"), "{}", s.config());
    for bad in [json!({ "type": "vsphere", "server": "https://x/y", "user": "u", "password": "p" }), json!({ "type": "vsphere", "server": "x" }), json!({ "type": "hyperv", "staging_dir": "rel" }), json!({ "type": "other" })] {
        vms["guests"] = json!([bad]);
        s.refused(Method::PUT, "setup/jobs/docs", vms.clone()).await;
    }
    let ask = json!({ "type": "vsphere", "server": "127.0.0.1:1", "user": "me", "password": "${file:/etc/passwd}" });
    let e = s.refused(Method::POST, "setup/guests", ask).await;
    assert!(e.contains("cannot reach") && !e.contains("root:"), "{e}");
    vms["guests"] = json!([]);
    s.ok(Method::PUT, "setup/jobs/docs", Some(vms)).await;

    // backup, restore, download
    s.ok(Method::POST, "jobs/docs/run", None).await;
    s.until(|o| o["jobs"][0]["last"]["status"] == "success").await;
    let id = s.ok(Method::GET, "repositories/main/snapshots", None).await[0]["id"].as_str().unwrap().to_string();
    // Backups hold the real path; the temporary folder may be given by another name (RUNNER~1, a symlink).
    let inside = cron_backup_recovery::backup::repo_path(&std::fs::canonicalize(&src).unwrap()).0;
    let restore = |target: String| json!({ "repository": "main", "snapshot": id, "paths": [format!("{inside}/a [1]")], "target": target });
    assert!(s.refused(Method::POST, "restore", restore(s.dir("src"))).await.contains("not empty"));
    s.refused(Method::POST, "restore", restore("relative".into())).await;
    s.ok(Method::POST, "restore", Some(restore(s.dir("out")))).await;
    let o = s.until(|o| o["restores"][0]["last"]["status"].is_string()).await;
    assert_eq!(o["restores"][0]["last"]["status"], "success", "{}", o["restores"]);
    let out = files_in(&s.tmp.path().join("out"));
    assert_eq!(out.len(), 1, "only what was chosen: {out:?}");
    assert_eq!(std::fs::read_to_string(&out[0]).unwrap(), "precious");
    let url = |path: &str| reqwest::Url::parse_with_params(&format!("{}repositories/main/snapshots/{id}/download", s.base), [("path", path)]).unwrap();
    let get = |path: String| s.http.get(url(&path)).bearer_auth(&s.token).send();
    assert_eq!(get(format!("{inside}/other.txt")).await.unwrap().text().await.unwrap(), "other");
    assert_eq!(get("etc/passwd".into()).await.unwrap().status(), StatusCode::NOT_FOUND);

    // removing settings never removes backups
    let before = files_in(&s.tmp.path().join("repo")).len();
    s.ok(Method::DELETE, "setup/jobs/docs", None).await;
    s.ok(Method::DELETE, "setup/storage/main", None).await;
    assert_eq!(files_in(&s.tmp.path().join("repo")).len(), before);
    assert_eq!(s.until(|_| true).await["jobs"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn managing_must_be_switched_on() {
    let s = start().await;
    let bare = s.http.get(format!("{}setup/alerts", s.base)).send().await.unwrap();
    assert_eq!(bare.status(), StatusCode::UNAUTHORIZED);
    let forged = s.http.delete(format!("{}setup/jobs/x", s.base)).bearer_auth(&s.token).send().await.unwrap();
    assert_eq!(forged.status(), StatusCode::FORBIDDEN, "needs X-CBR");

    // the same server without `manage`, and without a token
    for (manage, token) in [(false, Some("sesame-sesame-sesame")), (true, None)] {
        let mut config = Config::load(&s.file).unwrap();
        config.web.manage = manage;
        let (_stop, stopped) = watch::channel(false);
        let listener = web::bind("127.0.0.1:0", true).await.unwrap();
        let base = format!("http://{}/api/", listener.local_addr().unwrap());
        tokio::spawn(web::serve(listener, JobRunner::new(Arc::new(config)), token.map(Into::into), stopped));
        for path in ["setup/alerts", "setup/folders?path=/", "setup/providers", "setup/jobs/x"] {
            let res = s.http.get(format!("{base}{path}")).bearer_auth("sesame-sesame-sesame").send().await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}");
        }
    }
}

/// A mail server that accepts one message.
async fn mail_server() -> (u16, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut read, mut write) = listener.accept().await.unwrap().0.into_split();
        let mut lines = BufReader::new(&mut read).lines();
        write.write_all(b"220 test\r\n").await.unwrap();
        let (mut all, mut data) = (String::new(), false);
        while let Ok(Some(line)) = lines.next_line().await {
            all += &format!("{line}\n");
            let reply: &[u8] = match (data, line.as_str()) {
                (true, ".") => { data = false; b"250 ok\r\n" }
                (true, _) => continue,
                (_, "DATA") => { data = true; b"354 go\r\n" }
                (_, "QUIT") => { let _ = write.write_all(b"221 bye\r\n").await; break; }
                _ => b"250 ok\r\n",
            };
            write.write_all(reply).await.unwrap();
        }
        all
    });
    (port, task)
}

#[tokio::test(flavor = "multi_thread")]
async fn alerts_arrive_by_mail() {
    let s = start().await;
    let (port, mail) = mail_server().await;
    let form = |to: Value| json!({ "webhook_url": null, "webhook_on": "problems", "email": { "server": "127.0.0.1", "port": port, "security": "none",
        "username": null, "password": null, "from": "cbr@example.com", "to": to, "on": "problems", "report_schedule": "@weekly" } });
    s.refused(Method::PUT, "setup/alerts", form(json!(["not an address"]))).await;
    s.refused(Method::PUT, "setup/alerts", form(json!([]))).await;
    s.ok(Method::PUT, "setup/alerts", Some(form(json!(["me@example.com"])))).await;
    s.ok(Method::POST, "setup/alerts/test", None).await;
    let text = tokio::time::timeout(std::time::Duration::from_secs(20), mail).await.unwrap().unwrap();
    assert!(text.contains("RCPT TO:<me@example.com>") && text.contains("Subject: Backup report"), "{text}");

    let hook = json!({ "webhook_url": "https://hooks.slack.com/services/top-secret", "webhook_on": "always", "email": null });
    s.ok(Method::PUT, "setup/alerts", Some(hook)).await;
    let shown = s.ok(Method::GET, "setup/alerts", None).await;
    assert_eq!((&shown["webhook"], &shown["email"]), (&json!(true), &Value::Null));
    assert!(!shown.to_string().contains("top-secret") && !s.config().contains("top-secret"));
}

//! Virtual machines of VMware, Hyper-V and Proxmox, with stand-ins for the real systems.
#![cfg(unix)]

use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{rustls, server::TlsStream, TlsAcceptor};

// ---- a very small vCenter ------------------------------------------------

#[derive(Default)]
struct Inner {
    port: u16,
    calls: Vec<String>,
    /// Snapshots that exist, as "vm-1".
    snapshots: Vec<String>,
    disks: BTreeMap<String, Vec<u8>>,
    /// Machine whose disk arrives incomplete.
    broken: Option<String>,
    /// Machine that cannot be quiesced.
    restless: Option<String>,
    uploaded: Vec<u8>,
    /// Machines that were created: id, name, notes, running.
    made: Vec<(String, String, String, bool)>,
    count: usize,
    signed_in: bool,
}

type Vcenter = Arc<Mutex<Inner>>;

struct Tls(TcpListener, TlsAcceptor);

impl axum::serve::Listener for Tls {
    type Io = TlsStream<TcpStream>;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let Ok((stream, addr)) = self.0.accept().await else { continue };
            if let Ok(tls) = self.1.accept(stream).await {
                return (tls, addr);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

fn between<'a>(s: &'a str, a: &str, b: &str) -> &'a str {
    let rest = s.split_once(a).unwrap_or_else(|| panic!("no {a} in {s}")).1;
    rest.split_once(b).unwrap().0
}

fn prop(name: &str, val: &str) -> String {
    format!("<propSet><name>{name}</name>{val}</propSet>")
}

const OVF: &str = r#"<Envelope xmlns:ovf="o"><NetworkSection><Network ovf:name="LAN"/></NetworkSection></Envelope>"#;

async fn sdk(State(v): State<Vcenter>, body: String) -> Response {
    let mut v = v.lock().unwrap();
    let method = between(&body, "<soapenv:Body><", " ").to_string();
    let this = between(&body, "<_this", "</_this>").split_once('>').unwrap().1.to_string();
    v.calls.push(format!("{method} {this}"));
    let url = |v: &Inner, path: &str| format!("https://*:{}/{path}", v.port).replace("*", "127.0.0.1");
    let list = |kind: &str, ids: &[&str]| {
        let refs: String = ids.iter().map(|i| format!("<ManagedObjectReference type=\"{kind}\">{i}</ManagedObjectReference>")).collect();
        prop("view", &format!("<val>{refs}</val>"))
    };
    let object = |props: String| format!("<returnval><objects><obj type=\"X\">x</obj>{props}</objects></returnval>");
    let task = |ok: bool, result: &str| {
        let state = if ok { format!("<state>success</state>{result}") } else { "<state>error</state><error><localizedMessage>no quiet here</localizedMessage></error>".into() };
        object(prop("info", &format!("<val>{state}</val>")))
    };
    let answer = match method.as_str() {
        "RetrieveServiceContent" => "<returnval><rootFolder type=\"Folder\">root</rootFolder><propertyCollector type=\"PropertyCollector\">pc</propertyCollector>\
            <viewManager type=\"ViewManager\">views</viewManager><sessionManager type=\"SessionManager\">sm</sessionManager><ovfManager type=\"OvfManager\">om</ovfManager></returnval>".into(),
        "Login" => {
            v.signed_in = body.contains("<userName>me</userName><password>p&amp;&lt;w</password>");
            if !v.signed_in {
                return (StatusCode::INTERNAL_SERVER_ERROR, "<E><faultstring>Cannot complete login</faultstring></E>").into_response();
            }
            String::new()
        }
        _ if !v.signed_in => return StatusCode::FORBIDDEN.into_response(),
        "CreateContainerView" => format!("<returnval type=\"ContainerView\">view-{}</returnval>", between(&body, "<type>", "<")),
        "RetrievePropertiesEx" => {
            let about = between(&body, "<obj type=\"", "</obj>").split_once('>').unwrap().1;
            match about {
                // Machines come in two pages.
                "view-VirtualMachine" => format!("<returnval><token>t1</token><objects><obj type=\"VirtualMachine\">vm-1</obj>{}{}{}</objects></returnval>",
                    prop("name", "<val>web &amp; shop</val>"), prop("runtime.powerState", "<val>poweredOn</val>"), prop("config.template", "<val>false</val>")),
                "view-ResourcePool" => object(list("ResourcePool", &["pool-1", "pool-2"])),
                "view-Datastore" => object(list("Datastore", &["ds-1"])),
                "view-Datacenter" => object(list("Datacenter", &["dc-1"])),
                "view-Network" => object(list("Network", &["net-1"])),
                "pool-1" if body.contains("owner") => object(prop("owner", "<val type=\"C\">cl-1</val>") + &prop("parent", "<val type=\"C\">cl-1</val>")),
                "pool-2" if body.contains("owner") => object(prop("owner", "<val type=\"C\">cl-1</val>") + &prop("parent", "<val type=\"ResourcePool\">pool-1</val>")),
                "dc-1" if body.contains("vmFolder") => object(prop("vmFolder", "<val type=\"Folder\">folder-1</val>")),
                "net-1" => object(prop("name", "<val>LAN</val>")),
                "task-snap-failed" => task(false, ""),
                t if t.starts_with("task-snap-") => task(true, &format!("<result type=\"VirtualMachineSnapshot\">snap-{}</result>", &t[10..])),
                "task-gone" => task(true, ""),
                l if l.starts_with("lease-") => {
                    let id = &l[6..];
                    let url = url(&v, &format!("nfc/{id}/disk.vmdk"));
                    let device = format!("<deviceUrl><key>/{id}/disk0</key><importKey>dev-1</importKey><url>{url}</url><disk>true</disk><targetId>disk.vmdk</targetId></deviceUrl>");
                    object(prop("state", "<val>ready</val>") + &prop("info", &format!("<val>{device}</val>")))
                }
                _ if body.contains("<pathSet>name</pathSet>") => object(prop("name", "<val>cluster</val>")),
                _ => object(prop("config", "<val><hardware/></val>")),
            }
        }
        "ContinueRetrievePropertiesEx" => {
            let vm = |id: &str, name: &str, template: bool| format!("<objects><obj type=\"VirtualMachine\">{id}</obj>{}{}{}</objects>",
                prop("name", &format!("<val>{name}</val>")), prop("runtime.powerState", "<val>poweredOff</val>"), prop("config.template", &format!("<val>{template}</val>")));
            let made: String = v.made.iter().map(|(id, name, note, running)| format!("<objects><obj type=\"VirtualMachine\">{id}</obj>{}{}{}</objects>",
                prop("name", &format!("<val>{name}</val>")), prop("config.annotation", &format!("<val>{note}</val>")),
                prop("runtime.powerState", &format!("<val>{}</val>", if *running { "poweredOn" } else { "poweredOff" })))).collect();
            format!("<returnval>{}{}{made}</returnval>", vm("vm-2", "db", false), vm("vm-3", "a template", true))
        }
        "CreateSnapshot_Task" => {
            if v.restless.as_deref() == Some(&this) && body.contains("<quiesce>true") {
                "<returnval type=\"Task\">task-snap-failed</returnval>".into()
            } else {
                v.snapshots.push(this.clone());
                format!("<returnval type=\"Task\">task-snap-{this}</returnval>")
            }
        }
        "RemoveSnapshot_Task" => {
            v.snapshots.retain(|s| format!("snap-{s}") != this);
            "<returnval type=\"Task\">task-gone</returnval>".into()
        }
        "ExportSnapshot" => format!("<returnval type=\"HttpNfcLease\">lease-{}</returnval>", &this[5..]),
        "HttpNfcLeaseGetManifest" => {
            let id = &this[6..];
            format!("<returnval><key>/{id}/disk0</key><size>{}</size><disk>true</disk></returnval>", v.disks[id].len())
        }
        "CreateDescriptor" => format!("<returnval><ovfDescriptor>{}</ovfDescriptor></returnval>", OVF.replace('<', "&lt;")),
        "CreateImportSpec" => {
            assert!(body.contains("<networkMapping><name>LAN</name><network type=\"Network\">net-1</network></networkMapping>"), "{body}");
            v.count += 1;
            let id = format!("new-{}", v.count);
            v.disks.insert(id.clone(), vec![5; 1000]);
            v.made.push((id, between(&body, "<entityName>", "</entityName>").into(), String::new(), false));
            "<returnval><importSpec xsi:type=\"VirtualMachineImportSpec\" xmlns:xsi=\"i\"><configSpec/></importSpec><fileItem><deviceId>dev-1</deviceId><path>disk-0.vmdk</path><create>false</create></fileItem></returnval>".into()
        }
        "ImportVApp" => {
            assert!(this == "pool-1" && body.contains("<spec xsi:type=\"VirtualMachineImportSpec\"") && body.contains("</spec><folder type=\"Folder\">folder-1</folder>"), "{body}");
            "<returnval type=\"HttpNfcLease\">lease-new</returnval>".into()
        }
        "ReconfigVM_Task" | "Rename_Task" | "Destroy_Task" => {
            let at = v.made.iter().position(|m| m.0 == this).expect("only machines made by cbr are changed");
            match method.as_str() {
                "ReconfigVM_Task" => v.made[at].2 = between(&body, "<annotation>", "</annotation>").into(),
                "Rename_Task" => v.made[at].1 = between(&body, "<newName>", "</newName>").into(),
                _ => drop(v.made.remove(at)),
            }
            "<returnval type=\"Task\">task-gone</returnval>".into()
        }
        "DestroyView" | "Logout" | "HttpNfcLeaseComplete" | "HttpNfcLeaseAbort" | "HttpNfcLeaseProgress" => String::new(),
        other => panic!("unexpected call {other}"),
    };
    format!("<e:Envelope xmlns:e=\"s\"><e:Body><{method}Response xmlns=\"urn:vim25\">{answer}</{method}Response></e:Body></e:Envelope>").into_response()
}

async fn disk(State(v): State<Vcenter>, UrlPath((id, _)): UrlPath<(String, String)>) -> Response {
    let v = v.lock().unwrap();
    let data = v.disks[&id].clone();
    if v.broken.as_deref() == Some(&id) {
        return data[..data.len() / 2].to_vec().into_response();
    }
    data.into_response()
}

async fn upload(State(v): State<Vcenter>, headers: axum::http::HeaderMap, body: axum::body::Bytes) {
    assert_eq!(headers["content-length"], body.len().to_string());
    v.lock().unwrap().uploaded = body.to_vec();
}

/// Start it; writes its certificate authority to `ca`.
async fn vcenter(ca: &Path) -> (Vcenter, u16) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_cert = params.self_signed(&ca_key).unwrap();
    std::fs::write(ca, ca_cert.pem()).unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".into()]).unwrap().signed_by(&key, &ca_cert, &ca_key).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()))
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let noise = |seed: u8| blake3::Hasher::new().update(&[seed]).finalize_xof();
    let disk_of = |seed: u8| {
        let mut data = vec![0; 3_000_000];
        noise(seed).fill(&mut data);
        data
    };
    let state = Arc::new(Mutex::new(Inner { port, disks: [("vm-1".into(), disk_of(1)), ("vm-2".into(), disk_of(2))].into(), ..Default::default() }));
    let app = axum::Router::new()
        .route("/sdk", post(sdk))
        .route("/nfc/{id}/{file}", get(disk).post(upload))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(Tls(listener, TlsAcceptor::from(Arc::new(config))), app).await });
    (state, port)
}

// ---- running cbr ---------------------------------------------------------

struct Out {
    code: i32,
    text: String,
}

async fn cbr(dir: &Path, args: &[&str]) -> Out {
    let path = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap());
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_cbr"))
        .arg("-c")
        .arg(dir.join("cbr.toml"))
        .args(args)
        .env("PATH", path)
        .current_dir(dir)
        .output()
        .await
        .unwrap();
    Out { code: out.status.code().unwrap(), text: String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr) }
}

fn config(dir: &Path, job: &str) {
    let d = dir.display();
    std::fs::write(
        dir.join("cbr.toml"),
        format!("[general]\nstate_dir = '{d}/state'\n[repositories.r]\nbackend = 'fs'\npassword = 'abc'\noptions = {{ root = '{d}/repo' }}\n[jobs.vms]\nrepository = 'r'\nretention = {{ keep_last = 1 }}\n{job}"),
    )
    .unwrap();
}

fn program(dir: &Path, name: &str, script: &str) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join(name), format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn vsphere_machines_survive_a_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (server, port) = vcenter(&dir.join("ca.pem")).await;
    let job = format!("[[jobs.vms.vsphere]]\nserver = '127.0.0.1:{port}'\nuser = 'me'\npassword = 'p&<w'\n");
    config(dir, &job);
    assert_eq!(cbr(dir, &["init", "-r", "r"]).await.code, 0);

    let out = cbr(dir, &["run", "vms"]).await;
    assert!(out.code == 1 && out.text.contains("not trusted"), "{}", out.text);
    assert!(server.lock().unwrap().calls.is_empty(), "nothing is sent to a server that is not trusted");

    config(dir, &format!("{job}ca_file = '{}/ca.pem'\n", dir.display()));
    let out = cbr(dir, &["run", "vms"]).await;
    assert_eq!(out.code, 0, "{}", out.text);
    let list = cbr(dir, &["ls", "-r", "r", "latest"]).await.text;
    for part in ["web _ shop/disk-0.vmdk", "web _ shop/machine.ovf", "db/disk-0.vmdk", "db/vsphere-settings.xml"] {
        assert!(list.contains(part), "{part}: {list}");
    }
    assert!(!list.contains("template"), "{list}");
    {
        let s = server.lock().unwrap();
        assert!(s.snapshots.is_empty(), "{:?}", s.snapshots);
        assert!(s.calls.last().unwrap().starts_with("Logout"), "{:?}", s.calls);
    }

    // Restored as a new machine, with every byte of the disk.
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "db"]).await;
    assert!(out.code == 1 && out.text.contains("already a machine"), "{}", out.text);
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "db", "--name", "db-new"]).await;
    assert_eq!(out.code, 0, "{}", out.text);
    {
        let s = server.lock().unwrap();
        assert!(s.uploaded == s.disks["vm-2"], "{} bytes arrived", s.uploaded.len());
    }

    // The same from the dashboard.
    server.lock().unwrap().uploaded.clear();
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let listener = cron_backup_recovery::web::bind("127.0.0.1:0", true).await.unwrap();
    let base = format!("http://{}/api", listener.local_addr().unwrap());
    let text = std::fs::read_to_string(dir.join("cbr.toml")).unwrap() + "[web]\ntoken = 'secret'\nmanage = true\n";
    std::fs::write(dir.join("web.toml"), text).unwrap();
    let runner = cron_backup_recovery::scheduler::JobRunner::new(Arc::new(cron_backup_recovery::config::Config::load(&dir.join("web.toml")).unwrap()));
    tokio::spawn(cron_backup_recovery::web::serve(listener, runner, Some("secret".into()), stopped));
    let http = reqwest::Client::new();
    let get = async |path: String| -> serde_json::Value {
        let r = http.get(format!("{base}/{path}")).bearer_auth("secret").header("X-CBR", "1").send().await.unwrap();
        r.json().await.unwrap()
    };
    let id = get("repositories/r/snapshots".into()).await[0]["id"].as_str().unwrap().to_string();
    let at = format!("repositories/r/snapshots/{id}/machines");
    let list = get(at.clone()).await;
    assert!(list[0]["name"] == "db" && list[0]["restorable"] == true, "{list}");
    let machine = list[0]["path"].as_str().unwrap().to_string();
    let places = get(format!("{at}/places?machine={machine}")).await;
    assert!(places["pools"][0] == "cluster" && places["networks"][0] == "LAN", "{places}");
    let form = |name: &str| serde_json::json!({ "repository": "r", "snapshot": id, "machine": machine, "name": name, "pool": "cluster" });
    let post = |f| http.post(format!("{base}/restore-machine")).bearer_auth("secret").header("X-CBR", "1").json(&f).send();
    assert_eq!(post(form(" ")).await.unwrap().status(), 422);
    assert_eq!(post(form("web-made")).await.unwrap().status(), 202);
    for _ in 0..100 {
        let o = get("overview".into()).await;
        if o["restores"][0]["last"]["status"].is_string() {
            assert_eq!(o["restores"][0]["last"]["status"], "success", "{o}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    {
        let s = server.lock().unwrap();
        assert!(s.uploaded == s.disks["vm-2"], "{} bytes arrived", s.uploaded.len());
    }

    // One machine fails and one is not quiet: the rest is saved, and the good backup stays.
    {
        let mut s = server.lock().unwrap();
        assert_eq!(s.made.iter().map(|m| m.1.as_str()).collect::<Vec<_>>(), ["db-new", "web-made"]);
        s.made.clear();
        s.broken = Some("vm-2".into());
        s.restless = Some("vm-1".into());
    }
    let out = cbr(dir, &["run", "vms"]).await;
    assert_eq!(out.code, 3, "{}", out.text);
    for part in ["db was not backed up", "is incomplete", "could not be quiesced (no quiet here)", "old snapshots were kept"] {
        assert!(out.text.contains(part), "{part}: {}", out.text);
    }
    assert!(server.lock().unwrap().snapshots.is_empty(), "snapshots are deleted after errors too");
    assert!(cbr(dir, &["snapshots", "-r", "r"]).await.text.contains("2 snapshots"));
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "db", "--name", "x"]).await;
    assert!(out.code == 1 && out.text.contains("not complete"), "{}", out.text);

    // The repository fails in the middle: the snapshot in vSphere must go all the same.
    server.lock().unwrap().broken = None;
    {
        let mut s = server.lock().unwrap();
        let mut fresh = vec![0; 8_000_000];
        blake3::Hasher::new().update(b"fresh").finalize_xof().fill(&mut fresh);
        s.disks.insert("vm-2".into(), fresh);
        s.calls.clear();
    }
    let data = dir.join("repo/data");
    let lock = |mode| {
        for e in std::fs::read_dir(&data).unwrap() {
            std::fs::set_permissions(e.unwrap().path(), std::fs::Permissions::from_mode(mode)).unwrap();
        }
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    lock(0o500);
    let root = std::fs::write(data.join("x"), "").is_ok(); // root may write anyway
    let out = cbr(dir, &["run", "vms"]).await;
    lock(0o700);
    if !root {
        assert_eq!(out.code, 1, "{}", out.text);
        let s = server.lock().unwrap();
        assert!(s.calls.iter().any(|c| c.starts_with("CreateSnapshot")), "{:?}", s.calls);
        assert!(s.snapshots.is_empty(), "{:?}: {}", s.snapshots, out.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn standby_copies_follow_the_backups() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (server, port) = vcenter(&dir.join("ca.pem")).await;
    let login = format!("server = '127.0.0.1:{port}'\nuser = 'me'\npassword = 'p&<w'\nca_file = '{}/ca.pem'\n", dir.display());
    config(dir, &format!("[[jobs.vms.vsphere]]\n{login}[[jobs.vms.replicate]]\n{login}machines = ['db']\npool = 'cluster'\n"));
    assert_eq!(cbr(dir, &["init", "-r", "r"]).await.code, 0);
    let made = || server.lock().unwrap().made.clone();

    let out = cbr(dir, &["run", "vms"]).await;
    assert_eq!(out.code, 0, "{}", out.text);
    let first = made();
    assert!(first.len() == 1 && first[0].1 == "db-replica" && first[0].2.contains("cbr-replica:"), "{first:?}");
    {
        let s = server.lock().unwrap();
        assert!(s.uploaded == s.disks["vm-2"]);
    }

    // Nothing changed: the copy stays, and it is not backed up itself.
    let out = cbr(dir, &["run", "vms"]).await;
    assert!(out.code == 0 && out.text.contains("is up to date"), "{}", out.text);
    assert_eq!(made(), first);
    assert!(!cbr(dir, &["ls", "-r", "r", "latest"]).await.text.contains("db-replica"));

    // The machine changed, and an earlier copy was interrupted.
    {
        let mut s = server.lock().unwrap();
        s.disks.get_mut("vm-2").unwrap()[..1000].fill(7);
        s.made.push(("rest".into(), "db-replica (cbr 261227-010203, not finished)".into(), String::new(), false));
    }
    let out = cbr(dir, &["run", "vms"]).await;
    assert_eq!(out.code, 0, "{}", out.text);
    let second = made();
    assert!(second.len() == 1 && second[0].1 == "db-replica" && second[0].0 != first[0].0 && second[0].2 != first[0].2, "{second:?}");

    // In use, or made by someone else: never touched.
    for (note, running, why) in [(second[0].2.clone(), true, "is switched on"), ("my own".into(), false, "did not make")] {
        {
            let mut s = server.lock().unwrap();
            let b = s.disks["vm-2"][0].wrapping_add(1);
            s.disks.get_mut("vm-2").unwrap()[0] = b;
            (s.made[0].2, s.made[0].3) = (note, running);
        }
        let before = made();
        let out = cbr(dir, &["run", "vms"]).await;
        assert!(out.code == 3 && out.text.contains(why), "{}", out.text);
        assert_eq!(made(), before);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn hyperv_machines_are_exported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("stage")).unwrap();
    // The script is the last argument; which machine is in the environment.
    program(dir, "powershell", r#"
case "$*" in
  *Export-VM*)
    [ "$CBR_VM" = id-2 ] && { echo "Export-VM : no space" >&2; exit 1; }
    mkdir -p "$CBR_TO/web/Virtual Hard Disks" "$CBR_TO/web/Virtual Machines"
    echo disk > "$CBR_TO/web/Virtual Hard Disks/web.vhdx"; echo conf > "$CBR_TO/web/Virtual Machines/id-1.vmcx" ;;
  *Get-VM*) printf 'id-1\tRunning\t5000\tweb\r\nid-2\tOff\t\tbad one\r\n' ;;
esac"#);
    config(dir, &format!("[[jobs.vms.hyperv]]\nstaging_dir = '{}/stage'\n", dir.display()));
    assert_eq!(cbr(dir, &["init", "-r", "r"]).await.code, 0);
    let out = cbr(dir, &["run", "vms"]).await;
    assert!(out.code == 3 && out.text.contains("bad one was not backed up") && out.text.contains("no space"), "{}", out.text);
    assert_eq!(cbr(dir, &["cat", "-r", "r", "latest", "hyperv/web/Virtual Hard Disks/web.vhdx"]).await.text, "disk\n");
    assert_eq!(std::fs::read_dir(dir.join("stage")).unwrap().count(), 0, "the exports are deleted");

    // And created again.
    program(dir, "powershell", r#"
case "$*" in
  *Import-VM*)
    [ "$(cat "$(dirname "$CBR_FROM")/../Virtual Hard Disks/web.vhdx")" = disk ] || exit 7
    case "$CBR_FROM" in *.vmcx) ;; *) exit 8 ;; esac
    mkdir -p "$CBR_HOME"; echo "$CBR_NAME" > "$CBR_HOME/made"; echo "a network adapter is not connected" ;;
  *Get-VM*) [ "$CBR_NAME" = web ] && { echo "there is already a machine" >&2; exit 1; }; exit 0 ;;
esac"#);
    let folder = dir.join("vms");
    let folder = folder.to_str().unwrap();
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "web", "--folder", folder]).await;
    assert!(out.code == 1 && out.text.contains("already a machine"), "{}", out.text);
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "web", "--name", "web 2", "--folder", folder]).await;
    assert!(out.code == 0 && out.text.contains("not connected"), "{}", out.text);
    assert_eq!(std::fs::read_to_string(dir.join("vms/web 2/made")).unwrap(), "web 2\n");
    assert_eq!(std::fs::read_dir(dir.join("vms")).unwrap().count(), 1, "the temporary copy is deleted");
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "bad one", "--name", "x", "--folder", folder]).await;
    assert!(out.code == 1 && out.text.contains("not complete"), "{}", out.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn proxmox_machines_are_streamed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let node = cron_backup_recovery::repo::hostname();
    let node = node.split('.').next().unwrap();
    let guest = |id: u32, name: &str, kind: &str, node: &str| format!(r#"{{"vmid":{id},"name":"{name}","type":"{kind}","node":"{node}","status":"running"}}"#);
    let list = [guest(100, "web", "qemu", node), guest(101, "ct", "lxc", node), guest(102, "bad", "qemu", node), guest(103, "far", "qemu", "other-node")].join(",");
    program(dir, "pvesh", &format!("echo '[{list}]'"));
    program(dir, "vzdump", r#"
[ "$2 $3 $4 $5 $6 $7" = "--stdout 1 --mode snapshot --compress 0" ] || exit 9
printf 'image of %s' "$1"
[ "$1" = 102 ] && { echo "ERROR: backup failed" >&2; exit 5; }
exit 0"#);
    config(dir, "[[jobs.vms.proxmox]]\nexclude = ['none']\n");
    assert_eq!(cbr(dir, &["init", "-r", "r"]).await.code, 0);
    let out = cbr(dir, &["run", "vms"]).await;
    assert!(out.code == 3 && out.text.contains("bad was not backed up") && out.text.contains("ERROR: backup failed"), "{}", out.text);
    assert_eq!(cbr(dir, &["cat", "-r", "r", "latest", "proxmox/web/vzdump-qemu-100.vma"]).await.text, "image of 100");
    assert_eq!(cbr(dir, &["cat", "-r", "r", "latest", "proxmox/ct/vzdump-lxc-101.tar"]).await.text, "image of 101");
    let list = cbr(dir, &["ls", "-r", "r", "latest"]).await.text;
    assert!(!list.contains("far") && !list.contains("qemu-102") && list.contains("bad/INCOMPLETE.txt"), "{list}");

    // And created again.
    program(dir, "pvesh", r#"
[ "$3 $4" = "--vmid 100" ] && { echo "VM 100 already exists" >&2; exit 2; }
echo '"205"'"#);
    program(dir, "qmrestore", "echo \"$*\" > made; cat >> made; [ ! -e full ]");
    program(dir, "qm", "echo \"$*\" >> made");
    let made = || std::fs::read_to_string(dir.join("made")).unwrap();
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "web", "--name", "web-2", "--storage", "fast"]).await;
    assert!(out.code == 0 && out.text.contains("virtual machine 205"), "{}", out.text);
    assert_eq!(made(), "- 205 --unique 1 --storage fast\nimage of 100set 205 --name web-2\n");
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "web", "--id", "100"]).await;
    assert!(out.code == 1 && out.text.contains("already exists"), "{}", out.text);
    std::fs::write(dir.join("full"), "").unwrap();
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "web", "--keep-mac"]).await;
    assert!(out.code == 1 && out.text.contains("205 is not usable") && made().starts_with("- 205\n"), "{}", out.text);
    let out = cbr(dir, &["restore-vm", "-r", "r", "latest", "ct"]).await;
    assert!(out.code == 1 && out.text.contains("--storage"), "{}", out.text);
}

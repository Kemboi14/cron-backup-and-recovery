//! VMware vSphere: back up running virtual machines through the vCenter or ESXi web service.
//!
//! For each machine: take a temporary snapshot, download its disks (stream-optimized VMDK) and
//! an OVF description, and delete the snapshot. The result is what "Deploy OVF template" in the
//! vSphere client, `ovftool` and `govc` understand.

use crate::config::expand_env;
use crate::database::Store;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use roxmltree::{Document, Node};
use serde::Deserialize;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Snapshots with this name were made by cbr and are always deleted.
const SNAPSHOT: &str = "cbr-temporary";
/// Snapshots older than this were left by a run that was killed.
const LEFTOVER_HOURS: i64 = 12;
const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";

/// How to reach a vCenter or a single ESXi host.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct Login {
    /// Host name or address, optionally with a port.
    pub server: String,
    pub user: String,
    /// May be `${ENV_VAR}` or `${file:PATH}`.
    pub password: String,
    /// Certificate (PEM) that signed the server's one, e.g. the vCenter root certificate.
    pub ca_file: Option<PathBuf>,
    /// Accept any certificate. Someone in the network could then read the password.
    #[serde(default)]
    pub insecure: bool,
    /// User and password are taken as they are, without looking for `${`.
    #[serde(skip)]
    pub literal: bool,
}

/// Objects with their names.
type Named = Vec<(String, Object)>;

/// A managed object.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Object {
    kind: String,
    id: String,
}

impl Object {
    fn new(kind: &str, id: &str) -> Object {
        Object { kind: kind.into(), id: id.into() }
    }

    fn of(node: Node) -> Option<Object> {
        Some(Object { kind: node.attribute("type")?.into(), id: node.text()?.into() })
    }

    /// As the content of an element called `tag`.
    fn xml(&self, tag: &str) -> String {
        format!("<{tag} type=\"{}\">{}</{tag}>", escape(&self.kind), escape(&self.id))
    }
}

#[derive(Debug, Clone)]
pub struct Machine {
    object: Object,
    pub name: String,
    pub running: bool,
    /// Notes that people see in vSphere.
    note: String,
    /// Bytes on the datastores.
    pub size: u64,
}

impl Machine {
    pub fn id(&self) -> &str {
        &self.object.id
    }
}

/// A file of an exported machine.
struct Export {
    key: String,
    url: String,
    name: String,
    disk: bool,
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn child<'a>(node: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    node.children().find(|c| c.tag_name().name() == name)
}

fn text<'a>(node: Node<'a, 'a>, name: &str) -> Option<&'a str> {
    child(node, name)?.text()
}

fn find<'a>(doc: &'a Document, name: &str) -> Option<Node<'a, 'a>> {
    doc.descendants().find(|n| n.tag_name().name() == name)
}

/// Text that a server sent, without anything that could confuse a terminal.
fn message(node: Option<Node>) -> String {
    let t: String = node.map(|n| n.descendants().filter(|d| d.is_text()).filter_map(|d| d.text()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
    let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() { "no reason given".into() } else { t.chars().take(400).collect() }
}

impl Login {
    /// For what a person typed: it must not be able to name files or variables.
    pub fn literal(self) -> Login {
        Login { literal: true, ..self }
    }

    fn value(&self, text: &str) -> Result<String> {
        if self.literal { Ok(text.into()) } else { expand_env(text) }
    }

    pub fn validate(&self) -> Result<()> {
        let ok = |c: char| c.is_ascii_alphanumeric() || ".-:[]_".contains(c);
        if self.server.is_empty() || !self.server.chars().all(ok) {
            bail!("'{}' is not a server name; leave out https:// and paths", self.server);
        }
        Ok(())
    }
}

pub struct Client {
    http: reqwest::Client,
    server: String,
    content: Content,
    handle: tokio::runtime::Handle,
}

#[derive(Default)]
struct Content {
    root: Option<Object>,
    properties: Option<Object>,
    sessions: Option<Object>,
    views: Option<Object>,
    ovf: Option<Object>,
}

impl Client {
    pub async fn login(login: &Login) -> Result<Client> {
        login.validate()?;
        let mut http = reqwest::Client::builder()
            .cookie_store(true)
            .connect_timeout(Duration::from_secs(20))
            // Between two pieces of data, not for a whole disk.
            .read_timeout(Duration::from_secs(300))
            .danger_accept_invalid_certs(login.insecure);
        if let Some(file) = &login.ca_file {
            let pem = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
            for cert in reqwest::Certificate::from_pem_bundle(&pem)? {
                http = http.add_root_certificate(cert);
            }
        }
        let mut c = Client { http: http.build()?, server: login.server.clone(), content: Content::default(), handle: tokio::runtime::Handle::current() };
        let answer = c.call("RetrieveServiceContent", &Object::new("ServiceInstance", "ServiceInstance"), "").await.map_err(|e| {
            let all = format!("{e:#}").to_lowercase();
            if all.contains("certificate") {
                e.context(format!("{} has a certificate that is not trusted here. Give its certificate in ca_file or, only in a network you trust, accept any certificate (insecure = true)", login.server))
            } else {
                e.context(format!("cannot reach {}", login.server))
            }
        })?;
        let doc = Document::parse(&answer)?;
        let get = |name| find(&doc, name).and_then(Object::of);
        c.content = Content {
            root: get("rootFolder"),
            properties: get("propertyCollector"),
            sessions: get("sessionManager"),
            views: get("viewManager"),
            ovf: get("ovfManager"),
        };
        let password = login.value(&login.password)?;
        let body = format!("<userName>{}</userName><password>{}</password>", escape(&login.value(&login.user)?), escape(&password));
        c.call("Login", c.part(&c.content.sessions)?, &body).await.context("signing in")?;
        Ok(c)
    }

    fn part<'a>(&self, o: &'a Option<Object>) -> Result<&'a Object> {
        o.as_ref().with_context(|| format!("{} does not look like a vCenter or ESXi server", self.server))
    }

    pub async fn logout(&self) {
        if let Ok(s) = self.part(&self.content.sessions) {
            let _ = self.call("Logout", s, "").await;
        }
    }

    /// One method call. Returns the whole answer.
    async fn call(&self, method: &str, this: &Object, body: &str) -> Result<String> {
        let envelope = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             xmlns:xsi=\"{XSI}\" xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\"><soapenv:Body><{method} xmlns=\"urn:vim25\">{}{body}</{method}></soapenv:Body></soapenv:Envelope>",
            this.xml("_this")
        );
        let res = self
            .http
            .post(format!("https://{}/sdk", self.server))
            .header("Content-Type", "text/xml; charset=utf-8")
            // The oldest version that has all we use, so that old servers answer too.
            .header("SOAPAction", "urn:vim25/6.0")
            .timeout(Duration::from_secs(300))
            .body(envelope)
            .send()
            .await?;
        let status = res.status();
        let answer = res.text().await?;
        if !status.is_success() {
            let fault = Document::parse(&answer).ok().and_then(|d| find(&d, "faultstring").map(|n| message(Some(n))));
            bail!("{method}: {}", fault.unwrap_or_else(|| format!("the server answered {status}")));
        }
        Ok(answer)
    }

    /// Properties of one object, as the `propSet` elements of the answer.
    async fn get(&self, object: &Object, properties: &[&str]) -> Result<String> {
        let paths: String = properties.iter().map(|p| format!("<pathSet>{p}</pathSet>")).collect();
        let body = format!(
            "<specSet><propSet><type>{}</type>{paths}</propSet><objectSet>{}<skip>false</skip></objectSet></specSet><options></options>",
            escape(&object.kind),
            object.xml("obj")
        );
        self.call("RetrievePropertiesEx", self.part(&self.content.properties)?, &body).await
    }

    /// All machines that are not templates, by name.
    pub async fn machines(&self) -> Result<Vec<Machine>> {
        let body = format!("{}<type>VirtualMachine</type><recursive>true</recursive>", self.part(&self.content.root)?.xml("container"));
        let answer = self.call("CreateContainerView", self.part(&self.content.views)?, &body).await?;
        let view = find(&Document::parse(&answer)?, "returnval").and_then(Object::of).context("unexpected answer to CreateContainerView")?;
        let paths: String = ["name", "config.template", "runtime.powerState", "summary.storage.committed", "config.annotation"].iter().map(|p| format!("<pathSet>{p}</pathSet>")).collect();
        let body = format!(
            "<specSet><propSet><type>VirtualMachine</type>{paths}</propSet><objectSet>{}<skip>true</skip>\
             <selectSet xsi:type=\"TraversalSpec\"><name>view</name><type>ContainerView</type><path>view</path><skip>false</skip></selectSet></objectSet></specSet><options></options>",
            view.xml("obj")
        );
        let collector = self.part(&self.content.properties)?;
        let mut answer = self.call("RetrievePropertiesEx", collector, &body).await?;
        let mut out = Vec::new();
        loop {
            // Large sites are sent in pages.
            let token = {
                let doc = Document::parse(&answer)?;
                for o in doc.descendants().filter(|n| n.tag_name().name() == "objects") {
                    let Some(object) = child(o, "obj").and_then(Object::of) else { continue };
                    let value = |name: &str| {
                        o.children().filter(|p| p.tag_name().name() == "propSet").find(|p| text(*p, "name") == Some(name)).and_then(|p| text(p, "val"))
                    };
                    if value("config.template") == Some("true") {
                        continue;
                    }
                    out.push(Machine {
                        object,
                        // vSphere writes / \ and % in names as %2f, %5c and %25.
                        name: value("name").unwrap_or_default().replace("%2f", "/").replace("%5c", "\\").replace("%25", "%"),
                        running: value("runtime.powerState") == Some("poweredOn"),
                        note: value("config.annotation").unwrap_or_default().into(),
                        size: value("summary.storage.committed").and_then(|v| v.parse().ok()).unwrap_or(0),
                    });
                }
                find(&doc, "token").and_then(|t| t.text()).map(String::from)
            };
            match token {
                Some(t) => answer = self.call("ContinueRetrievePropertiesEx", collector, &format!("<token>{}</token>", escape(&t))).await?,
                None => break,
            }
        }
        let _ = self.call("DestroyView", &view, "").await;
        out.sort_by_key(|m| m.name.to_lowercase());
        Ok(out)
    }

    /// Wait for a task; returns the object it made, if any.
    async fn finish(&self, answer: &str) -> Result<Option<Object>> {
        let task = find(&Document::parse(answer)?, "returnval").and_then(Object::of).context("the server started no task")?;
        loop {
            let info = self.get(&task, &["info"]).await?;
            {
                let doc = Document::parse(&info)?;
                let val = find(&doc, "val").context("the server says nothing about the task")?;
                match text(val, "state") {
                    Some("success") => return Ok(child(val, "result").and_then(Object::of)),
                    Some("error") => {
                        let error = child(val, "error");
                        bail!("{}", message(error.and_then(|e| child(e, "localizedMessage")).or(error)));
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn take_snapshot(&self, m: &Machine, quiesce: bool) -> Result<Object> {
        let body = format!(
            "<name>{SNAPSHOT}</name><description>Made by cbr for a backup. It is deleted at the end.</description><memory>false</memory><quiesce>{}</quiesce>",
            quiesce && m.running
        );
        let answer = self.call("CreateSnapshot_Task", &m.object, &body).await?;
        self.finish(&answer).await?.context("the server did not name the snapshot")
    }

    async fn delete_snapshot(&self, snapshot: &Object) -> Result<()> {
        let answer = self.call("RemoveSnapshot_Task", snapshot, "<removeChildren>false</removeChildren><consolidate>true</consolidate>").await?;
        self.finish(&answer).await.map(|_| ())
    }

    /// Delete snapshots of runs that were killed: they grow until the datastore is full.
    async fn delete_leftovers(&self, m: &Machine) -> Result<()> {
        let answer = self.get(&m.object, &["snapshot"]).await?;
        let old: Vec<Object> = {
            let doc = Document::parse(&answer)?;
            let lists = doc.descendants().filter(|n| ["rootSnapshotList", "childSnapshotList"].contains(&n.tag_name().name()));
            lists
                .filter(|s| text(*s, "name") == Some(SNAPSHOT))
                .filter(|s| {
                    let made = text(*s, "createTime").and_then(|t| DateTime::parse_from_rfc3339(t).ok());
                    made.is_some_and(|t| (Utc::now() - t.with_timezone(&Utc)).num_hours() >= LEFTOVER_HOURS)
                })
                .filter_map(|s| child(s, "snapshot").and_then(Object::of))
                .collect()
        };
        for s in old {
            warn!("{}: deleting a snapshot left by an interrupted backup", m.name);
            self.delete_snapshot(&s).await?;
        }
        Ok(())
    }

    /// Wait until a lease is ready; returns its description.
    async fn lease_ready(&self, lease: &Object) -> Result<String> {
        loop {
            let answer = self.get(lease, &["state", "info", "error"]).await?;
            {
                let doc = Document::parse(&answer)?;
                let value = |name: &str| {
                    doc.descendants().filter(|p| p.tag_name().name() == "propSet").find(|p| text(*p, "name") == Some(name)).and_then(|p| child(p, "val"))
                };
                match value("state").and_then(|v| v.text()) {
                    Some("ready") => return Ok(answer.clone()),
                    Some("error") => bail!("the server refused the transfer: {}", message(value("error"))),
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    fn files_of(&self, lease_info: &str) -> Result<Vec<Export>> {
        let doc = Document::parse(lease_info)?;
        let files = doc.descendants().filter(|n| n.tag_name().name() == "deviceUrl");
        // A host that is addressed directly calls itself "*".
        let host = self.server.as_str();
        files
            .map(|d| {
                let url = text(d, "url").context("a disk has no address")?.replace("://*/", &format!("://{host}/")).replace("://*:443/", &format!("://{host}/"));
                Ok(Export {
                    key: text(d, "key").unwrap_or_default().into(),
                    name: text(d, "targetId").unwrap_or_default().into(),
                    disk: text(d, "disk") == Some("true"),
                    url,
                })
            })
            .collect()
    }

    /// Keeps a lease alive until dropped. Without this the server gives up after 5 minutes.
    fn keep_alive(self: &Arc<Self>, lease: &Object) -> KeepAlive {
        let (client, lease) = (self.clone(), lease.clone());
        KeepAlive(self.handle.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                if let Err(e) = client.call("HttpNfcLeaseProgress", &lease, "<percent>50</percent>").await {
                    debug!("keeping the transfer alive: {e:#}");
                }
            }
        }))
    }

    /// The machine as OVF, which needs the sizes of the files.
    async fn descriptor(&self, m: &Machine, files: &[(String, String, u64)]) -> Result<String> {
        let list: String = files
            .iter()
            .map(|(key, name, size)| format!("<ovfFiles><deviceId>{}</deviceId><path>{}</path><size>{size}</size></ovfFiles>", escape(key), escape(name)))
            .collect();
        let body = format!("{}<cdp>{list}<name>{}</name></cdp>", m.object.xml("obj"), escape(&m.name));
        let answer = self.call("CreateDescriptor", self.part(&self.content.ovf)?, &body).await?;
        let doc = Document::parse(&answer)?;
        match find(&doc, "ovfDescriptor").and_then(|n| n.text()) {
            Some(ovf) => Ok(ovf.to_string()),
            None => bail!("{}", message(find(&doc, "error"))),
        }
    }

    /// Back up one machine below `base`. For a thread that may block, not for async code.
    /// Returns things that went wrong but did not stop the backup.
    pub fn backup(self: &Arc<Self>, m: &Machine, quiesce: bool, base: &str, store: Store<'_>) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        if let Err(e) = self.handle.block_on(self.delete_leftovers(m)) {
            notes.push(format!("an old snapshot of cbr could not be deleted: {e:#}"));
        }
        info!("{}: taking a snapshot", m.name);
        let snapshot = match self.handle.block_on(self.take_snapshot(m, quiesce)) {
            Err(e) if quiesce && m.running => {
                notes.push(format!(
                    "it could not be quiesced ({e:#}), so this backup is like after a power cut. Install or start VMware Tools, or set quiesce = false"
                ));
                self.handle.block_on(self.take_snapshot(m, false))
            }
            other => other,
        }
        .context("taking a snapshot")?;
        let copied = self.copy(m, &snapshot, base, store, &mut notes);
        // Also after an error: a snapshot that stays grows until the datastore is full.
        let deleted = self.handle.block_on(async {
            match self.delete_snapshot(&snapshot).await {
                Ok(()) => Ok(()),
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    self.delete_snapshot(&snapshot).await
                }
            }
        });
        if let Err(e) = deleted {
            let text = format!("DELETE THE SNAPSHOT '{SNAPSHOT}' in vSphere: cbr could not ({e:#}). It grows until the datastore is full");
            warn!("{}: {text}", m.name);
            if let Err(e) = copied {
                return Err(e.context(text));
            }
            notes.push(text);
        }
        copied.map(|()| notes)
    }

    fn copy(self: &Arc<Self>, m: &Machine, snapshot: &Object, base: &str, store: Store<'_>, notes: &mut Vec<String>) -> Result<()> {
        let answer = self.handle.block_on(self.call("ExportSnapshot", snapshot, ""))?;
        let lease = find(&Document::parse(&answer)?, "returnval").and_then(Object::of).context("the server gave no transfer lease")?;
        let saved = match self.download(m, &lease, base, store) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.handle.block_on(self.call("HttpNfcLeaseAbort", &lease, ""));
                return Err(e);
            }
        };
        self.handle.block_on(self.call("HttpNfcLeaseComplete", &lease, "")).context("ending the transfer")?;
        let settings = self.handle.block_on(self.get(&m.object, &["config"]))?;
        store(&format!("{base}/vsphere-settings.xml"), &mut settings.as_bytes())?;
        match self.handle.block_on(self.descriptor(m, &saved)) {
            Ok(ovf) => store(&format!("{base}/machine.ovf"), &mut ovf.as_bytes()).map(|_| ())?,
            Err(e) => notes.push(format!("vSphere made no OVF description ({e:#}). The disks are saved, but the machine must be created by hand")),
        }
        Ok(())
    }

    /// Store the files of a lease; returns key, name and size of each.
    fn download(self: &Arc<Self>, m: &Machine, lease: &Object, base: &str, store: Store<'_>) -> Result<Vec<(String, String, u64)>> {
        let files = self.files_of(&self.handle.block_on(self.lease_ready(lease))?)?;
        let _alive = self.keep_alive(lease);
        if !files.iter().any(|f| f.disk) {
            bail!("it has no disk that can be backed up. Independent and raw disks are left out of snapshots");
        }
        let mut saved = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let end = f.name.rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).unwrap_or("file");
            // Numbered: two disks on different datastores can have the same name.
            let name = if f.disk { format!("disk-{i}.vmdk") } else { format!("{i}-{}", crate::image::safe_name(end)) };
            info!("{}: copying {name}", m.name);
            // vCenter sends clients to the ESXi host that has the disk.
            let host = reqwest::Url::parse(&f.url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
            let response = self.handle.block_on(self.http.get(&f.url).send()).and_then(|r| r.error_for_status());
            let response = response.map_err(|e| e.without_url()).with_context(|| format!("downloading a disk from {host}"))?;
            let mut reader = Reader { response, handle: self.handle.clone(), buffer: Vec::new(), at: 0 };
            let size = store(&format!("{base}/{name}"), &mut reader)?;
            if f.disk && size == 0 {
                bail!("the server sent an empty disk");
            }
            saved.push((f.key.clone(), name, size));
        }
        // Old servers have no manifest.
        if let Ok(manifest) = self.handle.block_on(self.call("HttpNfcLeaseGetManifest", lease, "")) {
            let doc = Document::parse(&manifest)?;
            for entry in doc.descendants().filter(|n| n.tag_name().name() == "returnval") {
                let sent = text(entry, "size").and_then(|s| s.parse::<u64>().ok());
                let got = saved.iter().find(|(key, ..)| Some(key.as_str()) == text(entry, "key"));
                if let (Some(sent), Some((_, name, got))) = (sent, got) {
                    if sent != *got {
                        bail!("{name} is incomplete: {got} of {sent} bytes arrived");
                    }
                }
            }
        }
        Ok(saved)
    }

    /// All objects of a kind.
    async fn objects(&self, kind: &str) -> Result<Vec<Object>> {
        let body = format!("{}<type>{kind}</type><recursive>true</recursive>", self.part(&self.content.root)?.xml("container"));
        let answer = self.call("CreateContainerView", self.part(&self.content.views)?, &body).await?;
        let view = find(&Document::parse(&answer)?, "returnval").and_then(Object::of).context("unexpected answer to CreateContainerView")?;
        let list = self.get(&view, &["view"]).await;
        let _ = self.call("DestroyView", &view, "").await;
        let list = list?;
        let doc = Document::parse(&list)?;
        Ok(doc.descendants().filter(|n| n.tag_name().name() == "ManagedObjectReference").filter_map(Object::of).collect())
    }

    async fn name_of(&self, o: &Object) -> Result<String> {
        let answer = self.get(o, &["name"]).await?;
        Ok(find(&Document::parse(&answer)?, "val").and_then(|n| n.text()).unwrap_or_default().to_string())
    }

    /// The object of a kind with this name, or the only one.
    async fn named(&self, kind: &str, name: Option<&str>) -> Result<Object> {
        let mut found = Vec::new();
        for o in self.objects(kind).await? {
            found.push((self.name_of(&o).await?, o));
        }
        pick(found, name)
    }

    async fn names(&self, kind: &str) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for o in self.objects(kind).await? {
            out.push(self.name_of(&o).await?);
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// A resource pool. The main pool of each cluster or single host goes by the name of that;
    /// others are "CLUSTER/POOL".
    async fn pool(&self, name: Option<&str>) -> Result<Object> {
        let (mut main, all) = self.pools().await?;
        if name.is_none() && main.len() == 1 {
            return Ok(main.remove(0).1);
        }
        pick(all, name)
    }

    /// The main pools, and all pools.
    async fn pools(&self) -> Result<(Named, Named)> {
        let (mut main, mut all) = (Vec::new(), Vec::new());
        for o in self.objects("ResourcePool").await? {
            let answer = self.get(&o, &["owner", "parent"]).await?;
            let (owner, parent) = {
                let doc = Document::parse(&answer)?;
                let value = |name: &str| {
                    doc.descendants().filter(|p| p.tag_name().name() == "propSet").find(|p| text(*p, "name") == Some(name)).and_then(|p| child(p, "val")).and_then(Object::of)
                };
                (value("owner"), value("parent"))
            };
            let owner_name = self.name_of(owner.as_ref().context("a resource pool has no owner")?).await?;
            if parent == owner {
                main.push((owner_name.clone(), o.clone()));
                all.push((owner_name, o));
            } else {
                all.push((format!("{owner_name}/{}", self.name_of(&o).await?), o));
            }
        }
        Ok((main, all))
    }

    /// Which network each one in the OVF description becomes: the one with the same name, or `other`.
    async fn networks(&self, ovf: &str, other: Option<&str>) -> Result<String> {
        let names: Vec<String> = {
            let doc = Document::parse(ovf).context("the OVF description is damaged")?;
            let nodes = doc.descendants().filter(|n| n.tag_name().name() == "Network");
            nodes.filter_map(|n| n.attributes().find(|a| a.name() == "name").map(|a| a.value().to_string())).collect()
        };
        let mut out = String::new();
        for name in names {
            let found = match (self.named("Network", Some(&name)).await, other) {
                (Ok(n), _) => n,
                (Err(_), Some(other)) => self.named("Network", Some(other)).await?,
                (Err(e), None) => return Err(e.context("network (choose another one with --network)")),
            };
            out += &format!("<networkMapping><name>{}</name>{}</networkMapping>", escape(&name), found.xml("network"));
        }
        Ok(out)
    }

    /// Create a new, switched-off machine from an OVF description and its disks.
    pub async fn deploy(self: &Arc<Self>, ovf: &str, name: &str, place: &Place, disks: Vec<Upload>) -> Result<()> {
        if self.machines().await?.iter().any(|m| m.name == name) {
            bail!("there is already a machine called '{name}'. Choose another name");
        }
        let pool = self.pool(place.pool.as_deref()).await.context("cluster or host (--pool)")?;
        let datastore = self.named("Datastore", place.datastore.as_deref()).await.context("datastore (--datastore)")?;
        let center = self.named("Datacenter", place.datacenter.as_deref()).await.context("datacenter (--datacenter)")?;
        let answer = self.get(&center, &["vmFolder"]).await?;
        let folder = find(&Document::parse(&answer)?, "val").and_then(Object::of).context("the datacenter has no folder for machines")?;
        let networks = self.networks(ovf, place.network.as_deref()).await?;
        let body = format!(
            "<ovfDescriptor>{}</ovfDescriptor>{}{}<cisp><locale></locale><deploymentOption></deploymentOption><entityName>{}</entityName>{networks}<diskProvisioning>thin</diskProvisioning></cisp>",
            escape(ovf), pool.xml("resourcePool"), datastore.xml("datastore"), escape(name)
        );
        let answer = self.call("CreateImportSpec", self.part(&self.content.ovf)?, &body).await.context("reading the OVF description")?;
        let (spec, items) = {
            let doc = Document::parse(&answer)?;
            if let Some(e) = doc.descendants().find(|n| n.tag_name().name() == "error" && n.has_children()) {
                bail!("vSphere cannot use the description: {}", message(child(e, "localizedMessage").or(Some(e))));
            }
            let spec = find(&doc, "importSpec").context("vSphere made nothing of the description")?;
            let items: Vec<(String, String, bool)> = doc
                .descendants()
                .filter(|n| n.tag_name().name() == "fileItem")
                .filter_map(|n| Some((text(n, "deviceId")?.to_string(), text(n, "path")?.to_string(), text(n, "create") == Some("true"))))
                .collect();
            (rename(&answer[spec.range()], "importSpec", "spec"), items)
        };
        let answer = self.call("ImportVApp", &pool, &format!("{spec}{}", folder.xml("folder"))).await.context("creating the machine")?;
        let lease = find(&Document::parse(&answer)?, "returnval").and_then(Object::of).context("the server gave no transfer lease")?;
        let work = async {
            let info = self.lease_ready(&lease).await?;
            let _alive = self.keep_alive(&lease);
            let targets: Vec<(String, String)> = {
                let doc = Document::parse(&info)?;
                let urls = doc.descendants().filter(|n| n.tag_name().name() == "deviceUrl");
                urls.filter_map(|d| Some((text(d, "importKey")?.to_string(), text(d, "url")?.replace("://*/", &format!("://{}/", self.server))))).collect()
            };
            if let Some((_, path, _)) = items.iter().find(|(_, path, _)| !disks.iter().any(|d| d.name == *path)) {
                bail!("the backup does not contain {path}, which its description needs");
            }
            for disk in disks {
                let Some((device, _, create)) = items.iter().find(|(_, path, _)| *path == disk.name) else { continue };
                let (_, url) = targets.iter().find(|(key, _)| key == device).with_context(|| format!("vSphere has no place for {}", disk.name))?;
                info!("uploading {}", disk.name);
                let request = if *create { self.http.put(url).header("Overwrite", "t") } else { self.http.post(url).header("Content-Type", "application/x-vnd.vmware-streamVmdk") };
                let sent = request.header("Content-Length", disk.size).body(disk.body).send().await;
                sent.and_then(|r| r.error_for_status()).map_err(|e| e.without_url()).with_context(|| format!("uploading {}", disk.name))?;
            }
            Ok(())
        };
        if let Err(e) = work.await {
            // This also removes the unfinished machine.
            let _ = self.call("HttpNfcLeaseAbort", &lease, "").await;
            return Err(e);
        }
        self.call("HttpNfcLeaseComplete", &lease, "").await.context("ending the transfer").map(|_| ())
    }
}

/// Where a restored machine goes. Unset is fine where there is only one choice.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Place {
    pub datacenter: Option<String>,
    pub datastore: Option<String>,
    pub pool: Option<String>,
    /// For networks that do not exist there.
    pub network: Option<String>,
}

pub struct Upload {
    pub name: String,
    pub size: u64,
    pub body: reqwest::Body,
}

struct KeepAlive(tokio::task::JoinHandle<()>);

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn pick(mut found: Named, name: Option<&str>) -> Result<Object> {
    let names = found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
    match name {
        Some(name) => match found.iter().filter(|(n, _)| n == name).collect::<Vec<_>>().as_slice() {
            [(_, one)] => Ok(one.clone()),
            [] => bail!("there is no '{name}'. There are: {names}"),
            _ => bail!("there are several called '{name}'"),
        },
        None if found.len() == 1 => Ok(found.remove(0).1),
        None if found.is_empty() => bail!("the server has none that this account can see"),
        None => bail!("choose one of: {names}"),
    }
}

/// The same XML element under another name.
fn rename(xml: &str, from: &str, to: &str) -> String {
    let start = xml.find(from).unwrap_or(0);
    let prefix = &xml[1..start.max(1)]; // a namespace prefix, if there is one
    let inner = xml.strip_suffix('>').and_then(|x| x.rfind("</").map(|i| &xml[start + from.len()..i]));
    match inner {
        Some(inner) => format!("<{prefix}{to}{inner}</{prefix}{to}>"),
        None => xml.into(),
    }
}

/// Reads a download from a thread that may block.
struct Reader {
    response: reqwest::Response,
    handle: tokio::runtime::Handle,
    buffer: Vec<u8>,
    at: usize,
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.buffer.len() {
            match self.handle.block_on(self.response.chunk()).map_err(|e| std::io::Error::other(e.without_url()))? {
                Some(data) => (self.buffer, self.at) = (data.to_vec(), 0),
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.buffer.len() - self.at);
        out[..n].copy_from_slice(&self.buffer[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// The description and the disks of a machine in a backup, ready to be sent.
async fn parts_of(repo: &Arc<crate::repo::Repo>, tree: &crate::model::Tree, saved: &crate::guest::Saved) -> Result<(String, Vec<Upload>)> {
    if !saved.complete {
        bail!("the backup of {} is not complete; use an older one", saved.name);
    }
    if saved.kind != "vsphere" || !saved.restorable {
        bail!("this backup has no machine.ovf. Restore the .vmdk files and create the machine by hand");
    }
    let mut ovf = Vec::new();
    let mut disks = Vec::new();
    for n in files_of(tree, saved) {
        let file = &n.path[saved.path.len() + 1..];
        if file == "machine.ovf" {
            for id in &n.chunks {
                ovf.extend(repo.get_chunk(id).await?);
            }
        } else {
            let repo = repo.clone();
            let chunks = futures::stream::iter(n.chunks.clone()).map(move |id| {
                let repo = repo.clone();
                async move { repo.get_chunk(&id).await.map_err(|e| std::io::Error::other(format!("{e:#}"))) }
            });
            disks.push(Upload { name: file.into(), size: n.size, body: reqwest::Body::wrap_stream(chunks.buffered(4)) });
        }
    }
    Ok((String::from_utf8(ovf)?, disks))
}

fn files_of<'a>(tree: &'a crate::model::Tree, saved: &crate::guest::Saved) -> impl Iterator<Item = &'a crate::model::Node> {
    let below = format!("{}/", saved.path);
    tree.nodes.iter().filter(move |n| n.kind == crate::model::NodeKind::File && n.path.starts_with(&below))
}

// ---- standby copies ------------------------------------------------------

/// In the notes of a machine: it is a copy that cbr may replace.
const REPLICA: &str = "cbr-replica:";
const UNFINISHED: &str = ", not finished)";

/// One `[[jobs.NAME.replicate]]` entry: switched-off copies of the machines on another server.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplicateConfig {
    pub server: String,
    pub user: String,
    pub password: String,
    pub ca_file: Option<PathBuf>,
    #[serde(default)]
    pub insecure: bool,
    /// Names or patterns. Default: every VMware machine of the job.
    #[serde(default)]
    pub machines: Vec<String>,
    /// Added to the name of the machine. Default: "-replica".
    pub suffix: Option<String>,
    pub datacenter: Option<String>,
    pub datastore: Option<String>,
    pub pool: Option<String>,
    pub network: Option<String>,
}

impl ReplicateConfig {
    fn login(&self) -> Login {
        Login { server: self.server.clone(), user: self.user.clone(), password: self.password.clone(), ca_file: self.ca_file.clone(), insecure: self.insecure, ..Default::default() }
    }

    fn place(&self) -> Place {
        Place { datacenter: self.datacenter.clone(), datastore: self.datastore.clone(), pool: self.pool.clone(), network: self.network.clone() }
    }

    fn suffix(&self) -> &str {
        self.suffix.as_deref().unwrap_or("-replica")
    }

    pub fn validate(&self) -> Result<()> {
        self.login().validate()?;
        crate::backup::build_globset(&self.machines).context("replicate: machines")?;
        if self.suffix().trim().is_empty() || self.suffix().len() > 30 || self.suffix().contains(['/', '\\', '%']) {
            bail!("replicate: the suffix must have 1 to 30 characters, without / \\ and %");
        }
        Ok(())
    }
}

/// What a copy was made from: it is made again only if this changed.
fn state_of(tree: &crate::model::Tree, saved: &crate::guest::Saved) -> String {
    let mut h = blake3::Hasher::new();
    for n in files_of(tree, saved).filter(|n| n.path.ends_with(".vmdk")) {
        h.update(n.path.as_bytes());
        n.chunks.iter().for_each(|c| { h.update(c.as_bytes()); });
    }
    h.finalize().to_hex()[..32].to_string()
}

/// Bring the standby copies up to date with a backup. Returns what was done and what went wrong.
pub async fn replicate(repo: &Arc<crate::repo::Repo>, tree: &crate::model::Tree, to: &ReplicateConfig) -> Result<(Vec<String>, Vec<String>)> {
    let wanted = crate::backup::build_globset(&to.machines)?;
    let machines: Vec<_> = crate::guest::saved(tree)
        .into_iter()
        .filter(|s| s.kind == "vsphere" && (to.machines.is_empty() || wanted.is_match(&s.name)))
        .collect();
    if machines.is_empty() {
        bail!("no VMware machine in the backup matches");
    }
    let client = Arc::new(Client::login(&to.login()).await?);
    let (mut done, mut wrong) = (Vec::new(), Vec::new());
    for m in &machines {
        match client.replicate(repo, tree, m, to).await {
            Ok(text) => done.push(format!("{}: {text}", m.name)),
            Err(e) => wrong.push(format!("the standby copy of {} was not updated: {e:#}", m.name)),
        }
    }
    client.logout().await;
    Ok((done, wrong))
}

impl Machine {
    /// Whether cbr made it as a standby copy, finished or not.
    pub fn is_replica(&self) -> bool {
        self.name.ends_with(UNFINISHED) || self.is_finished_replica()
    }

    fn is_finished_replica(&self) -> bool {
        self.note.lines().any(|l| l.starts_with(REPLICA))
    }
}

impl Client {
    async fn find_machine(&self, name: &str) -> Result<Option<Machine>> {
        Ok(self.machines().await?.into_iter().find(|m| m.name == name))
    }

    async fn destroy(&self, m: &Machine) -> Result<()> {
        info!("deleting {}", m.name);
        let answer = self.call("Destroy_Task", &m.object, "").await?;
        self.finish(&answer).await.map(|_| ())
    }

    async fn replicate(self: &Arc<Self>, repo: &Arc<crate::repo::Repo>, tree: &crate::model::Tree, saved: &crate::guest::Saved, to: &ReplicateConfig) -> Result<String> {
        let name = format!("{}{}", saved.name, to.suffix());
        let mark = format!("{REPLICA}{}:{}", state_of(tree, saved), saved.path);
        // A machine that someone uses, or that is not ours, is never touched.
        let ours = |m: &Machine| -> Result<()> {
            if !m.is_finished_replica() {
                bail!("there is a machine called '{}' that cbr did not make", m.name);
            }
            if m.running {
                bail!("'{}' is switched on. It is left as it is", m.name);
            }
            Ok(())
        };
        if let Some(old) = self.find_machine(&name).await? {
            ours(&old)?;
            if old.note.lines().any(|l| l == mark) {
                return Ok(format!("{name} is up to date"));
            }
        }
        // The folder on the datastore keeps this first name, so it must be a new one each time.
        let begin = format!("{name} (cbr ");
        let new = format!("{begin}{}{UNFINISHED}", Utc::now().format("%y%m%d-%H%M%S"));
        if new.chars().count() > 80 {
            bail!("the name '{name}' is too long");
        }
        for rest in self.machines().await?.iter().filter(|m| m.name.starts_with(&begin) && m.name.ends_with(UNFINISHED)) {
            if rest.running {
                bail!("'{}' is switched on", rest.name);
            }
            self.destroy(rest).await.context("deleting the rest of an interrupted copy")?;
        }
        let (ovf, disks) = parts_of(repo, tree, saved).await?;
        self.deploy(&ovf, &new, &to.place(), disks).await?;
        let made = self.find_machine(&new).await?.context("the server does not show the new machine")?;
        let note = format!("Standby copy of {}, made by cbr. It is replaced after backups while it is switched off.\nTo keep this machine for good, delete this text.\n{mark}", saved.name);
        let answer = self.call("ReconfigVM_Task", &made.object, &format!("<spec><annotation>{}</annotation></spec>", escape(&note))).await?;
        self.finish(&answer).await.context("marking the copy")?;
        // The old copy goes only now that the new one is complete. It may be in use by now.
        if let Some(old) = self.find_machine(&name).await? {
            ours(&old)?;
            self.destroy(&old).await.context("deleting the old copy")?;
        }
        let answer = self.call("Rename_Task", &made.object, &format!("<newName>{}</newName>", escape(&name))).await?;
        self.finish(&answer).await.context("naming the copy")?;
        Ok(format!("{name} is up to date on {}", self.server))
    }
}

/// Create a machine again from its backup, under a new name.
pub async fn restore(repo: &Arc<crate::repo::Repo>, tree: &crate::model::Tree, saved: &crate::guest::Saved, login: &Login, name: &str, place: &Place) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        bail!("the name of the new machine must have 1 to 80 characters");
    }
    let (ovf, disks) = parts_of(repo, tree, saved).await?;
    let client = Arc::new(Client::login(login).await?);
    let result = client.deploy(&ovf, name, place, disks).await;
    client.logout().await;
    result
}

/// Names to choose from when a machine is restored.
#[derive(Debug, Default, serde::Serialize)]
pub struct Places {
    pub datacenters: Vec<String>,
    pub datastores: Vec<String>,
    pub pools: Vec<String>,
    pub networks: Vec<String>,
}

pub async fn places(login: &Login) -> Result<Places> {
    let work = async {
        let c = Client::login(login).await?;
        let all = async {
            let (_, pools) = c.pools().await?;
            Ok(Places {
                datacenters: c.names("Datacenter").await?,
                datastores: c.names("Datastore").await?,
                pools: pools.into_iter().map(|(n, _)| n).collect(),
                networks: c.names("Network").await?,
            })
        };
        let all: Result<Places> = all.await;
        c.logout().await;
        all
    };
    tokio::time::timeout(Duration::from_secs(60), work).await.map_err(|_| anyhow!("no answer within 60 seconds"))?
}

/// For the dashboard: what is there to choose from.
pub async fn list(login: &Login) -> Result<Vec<Machine>> {
    let work = async {
        let client = Client::login(login).await?;
        let machines = client.machines().await;
        client.logout().await;
        machines
    };
    tokio::time::timeout(Duration::from_secs(60), work).await.map_err(|_| anyhow!("no answer within 60 seconds"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_an_element() {
        assert_eq!(rename("<importSpec xsi:type=\"X\"><a>importSpec</a></importSpec>", "importSpec", "spec"), "<spec xsi:type=\"X\"><a>importSpec</a></spec>");
        assert_eq!(rename("<v:importSpec><a/></v:importSpec>", "importSpec", "spec"), "<v:spec><a/></v:spec>");
    }

    #[test]
    fn refuses_odd_servers() {
        let login = |s: &str| Login { server: s.into(), ..Default::default() }.validate();
        assert!(login("vc.example.com:8443").is_ok() && login("[fd00::1]").is_ok());
        for bad in ["", "https://vc", "vc/sdk", "a@b"] {
            assert!(login(bad).is_err(), "{bad}");
        }
    }
}

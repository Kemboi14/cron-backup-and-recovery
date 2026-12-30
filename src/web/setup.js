"use strict";

// The Setup page: storage, jobs and alerts. Uses the helpers of app.js.

const send = (method, path, body) => api("setup/" + path, { method, body: body && JSON.stringify(body) });
const part = encodeURIComponent;
let providers = null;
/** Values typed into forms belong to the page that is open now. */
let setupKey = null;

// ---- form pieces ---------------------------------------------------------

let fieldId = 0;
function field(label, input, help, ...beside) {
  const id = `f${++fieldId}`;
  input.id = id;
  if (help) input.setAttribute("aria-describedby", id + "h");
  return h("div", { className: "field" }, h("label", { htmlFor: id }, label), beside.length ? h("div", { className: "row" }, input, beside) : input, help && h("p", { id: id + "h", className: "help" }, help));
}
const text = (value, props) => h("input", { type: "text", value: value ?? "", spellcheck: false, autocomplete: "off", ...props });
const secret = (props) => h("input", { type: "password", autocomplete: "new-password", ...props });
const select = (options, value, props) => {
  const el = h("select", props, options.map(([v, name]) => h("option", { value: v }, name)));
  el.value = value;
  return el;
};
const tick = (label, checked, help, onchange) => {
  const box = h("input", { type: "checkbox", checked, onchange });
  const el = h("label", { className: "tick" }, box, h("span", {}, label, help && h("small", {}, help)));
  el.box = box;
  return el;
};
const group = (title, about, ...children) => h("section", { className: "panel form-part" }, title && h("h3", {}, title), about && h("p", { className: "help" }, about), ...children);

/** A form with a place for errors. `submit` may throw. */
function formOf(children, buttons, submit) {
  const problem = h("p", { className: "extra failed", role: "alert", hidden: true });
  const form = h("form", { className: "setup-form", noValidate: true }, ...children, problem, h("div", { className: "row buttons" }, buttons));
  form.say = (message) => {
    problem.textContent = message || "";
    problem.hidden = !message;
    if (message) problem.scrollIntoView({ block: "nearest" });
  };
  form.busy = async (label, work) => {
    if (form.dataset.busy) return;
    form.dataset.busy = "1";
    const button = form.querySelector(".busy-label");
    const old = button?.textContent;
    if (button) button.textContent = label;
    for (const b of form.querySelectorAll(".buttons button")) b.disabled = true;
    form.say("");
    try {
      return await work();
    } catch (e) {
      form.say(e.message);
    } finally {
      delete form.dataset.busy;
      if (button) button.textContent = old;
      for (const b of form.querySelectorAll(".buttons button")) b.disabled = false;
    }
  };
  form.addEventListener("submit", (e) => { e.preventDefault(); submit(form); });
  return form;
}
const mainButton = (label) => h("button", { type: "submit", className: "primary busy-label" }, label);
const cancel = (to = "#setup") => h("a", { className: "cancel", href: to }, "Cancel");

/** Ask before something that is hard to undo. */
function confirmBox(title, message, action) {
  return new Promise((resolve) => {
    const dialog = h("dialog", { "aria-label": title }, h("form", { method: "dialog" }, h("h2", {}, title), h("p", {}, message),
      h("div", { className: "row" }, h("button", { value: "yes", className: "danger" }, action), h("button", { value: "", autofocus: true }, "Cancel"))));
    dialog.addEventListener("close", () => { resolve(dialog.returnValue === "yes"); dialog.remove(); });
    document.body.append(dialog);
    dialog.showModal();
  });
}

/** Let the person click through the folders of the server. */
function chooseFolder(start) {
  return new Promise((resolve) => {
    const list = h("div", { className: "folder-list" });
    const where = h("code", { className: "where" });
    const problem = h("p", { className: "error", role: "alert" });
    const use = h("button", { type: "button", className: "primary", onclick: () => close(where.textContent) }, "Use this folder");
    const dialog = h("dialog", { className: "folders", "aria-label": "Choose a folder" }, h("h2", {}, "Choose a folder"), where, problem, list,
      h("div", { className: "row" }, use, h("button", { type: "button", onclick: () => close(null) }, "Cancel")));
    const close = (value) => { dialog.returnValue = ""; dialog.close(); resolve(value); };
    dialog.addEventListener("cancel", () => resolve(null));
    dialog.addEventListener("close", () => dialog.remove());
    const open = async (path, fallback) => {
      try {
        const data = await api("setup/folders?path=" + part(path));
        problem.textContent = "";
        where.textContent = data.path;
        use.disabled = !data.path;
        const row = (name, to, up) => h("button", { type: "button", className: "folder", onclick: () => open(to) }, icon("dir"), up ? "Up one folder" : name);
        list.replaceChildren(...(data.parent != null ? [row("", data.parent, true)] : []), ...data.folders.map((f) => row(f.name, f.path)));
        if (!data.folders.length) list.append(h("p", { className: "muted none" }, "No folders in here."));
        list.scrollTop = 0;
      } catch (e) {
        if (fallback) return open("", false);
        problem.textContent = e.message;
      }
    };
    document.body.append(dialog);
    dialog.showModal();
    open(start || "", true);
  });
}
function folderInput(value, props) {
  const input = text(value, props);
  const button = h("button", { type: "button", onclick: async () => {
    const path = await chooseFolder(input.value.trim());
    if (path) { input.value = path; input.dispatchEvent(new Event("input")); }
  } }, "Browse");
  return [input, button];
}

// ---- schedules -----------------------------------------------------------

const pad = (n) => String(n).padStart(2, "0");
/** The choice in the form that matches a cron expression. */
function readSchedule(expr) {
  const base = { kind: "daily", time: "02:00", day: "0", date: "1", hours: "6", custom: expr || "" };
  if (!expr) return { ...base, kind: "none" };
  const named = { "@daily": "0 0 * * *", "@weekly": "0 0 * * 0", "@monthly": "0 0 1 * *", "@hourly": "0 */1 * * *" }[expr.trim()];
  const f = (named || expr).trim().split(/\s+/);
  const plain = (v, max) => /^\d+$/.test(v) && +v <= max;
  if (f.length !== 5 || f[3] !== "*" || !plain(f[0], 59)) return { ...base, kind: "custom" };
  const [min, hour, dom, , dow] = f;
  const step = /^\*\/(\d+)$/.exec(hour);
  if (step && min === "0" && dom === "*" && dow === "*" && ["1", "2", "3", "4", "6", "8", "12"].includes(step[1])) return { ...base, kind: "hours", hours: step[1] };
  if (!plain(hour, 23)) return { ...base, kind: "custom" };
  base.time = `${pad(hour)}:${pad(min)}`;
  if (dom === "*" && dow === "*") return base;
  if (dom === "*" && /^(1-5|MON-FRI)$/i.test(dow)) return { ...base, kind: "weekdays" };
  const day = /^[0-7]$/.test(dow) ? dow % 7 : SHORT_DAYS.indexOf(dow.toUpperCase());
  if (dom === "*" && day >= 0) return { ...base, kind: "weekly", day: String(day) };
  if (dow === "*" && plain(dom, 28) && +dom > 0) return { ...base, kind: "monthly", date: String(+dom) };
  return { ...base, kind: "custom" };
}

function scheduleInput(label, expr, noneLabel, fallback) {
  const s = readSchedule(expr === undefined ? fallback : expr);
  const kind = select([["daily", "Every day"], ["weekdays", "Monday to Friday"], ["weekly", "Every week"], ["monthly", "Every month"], ["hours", "Every few hours"], ["custom", "Cron expression"], ["none", noneLabel]], s.kind);
  const time = h("input", { type: "time", value: s.time, "aria-label": "Time" });
  const day = select(DAYS.map((d, i) => [String(i), d]), s.day, { "aria-label": "Day of the week" });
  const date = select(Array.from({ length: 28 }, (_, i) => [String(i + 1), `Day ${i + 1}`]), s.date, { "aria-label": "Day of the month" });
  const hours = select(["1", "2", "3", "4", "6", "8", "12"].map((n) => [n, n === "1" ? "Every hour" : `Every ${n} hours`]), s.hours, { "aria-label": "How often" });
  const custom = text(s.custom, { "aria-label": "Cron expression", placeholder: "0 2 * * *" });
  const value = () => {
    const [hh, mm] = (time.value || "02:00").split(":").map(Number);
    return { daily: `${mm} ${hh} * * *`, weekdays: `${mm} ${hh} * * MON-FRI`, weekly: `${mm} ${hh} * * ${SHORT_DAYS[day.value]}`,
      monthly: `${mm} ${hh} ${date.value} * *`, hours: `0 */${hours.value} * * *`, custom: custom.value.trim(), none: null }[kind.value];
  };
  const show = () => {
    time.hidden = ["hours", "custom", "none"].includes(kind.value);
    day.hidden = kind.value !== "weekly";
    date.hidden = kind.value !== "monthly";
    hours.hidden = kind.value !== "hours";
    custom.hidden = kind.value !== "custom";
  };
  kind.addEventListener("change", show);
  show();
  const id = `f${++fieldId}`;
  kind.id = id;
  const el = h("div", { className: "field" }, h("label", { htmlFor: id }, label), h("div", { className: "row" }, kind, day, date, hours, time, custom));
  el.value = value;
  return el;
}

// ---- pages ---------------------------------------------------------------

function setupPage() {
  const [, kind, name] = location.hash.slice(1).split("/").map((s) => { try { return decodeURIComponent(s); } catch { return ""; } });
  return { kind: kind || "", name };
}

/** Called when the page opens and after each refresh; forms are only built once. */
async function renderSetup() {
  const { kind, name } = setupPage();
  const box = $("setup");
  if (!overview.manage && overview.me.person && overview.me.role !== "admin") {
    setupKey = null;
    return render(box, "role", () => empty("Only for administrators", "Ask one of them to change settings, or to give you another role."));
  }
  if (!overview.manage) {
    setupKey = null;
    return render(box, "off", () => [h("h2", { className: "page-title" }, "Setup"), h("div", { className: "panel empty" },
      h("strong", {}, "Set up cbr from this page"),
      "Changing settings and restoring files here is off, because it needs a sign-in. Run this on the server, then restart cbr and open the link it prints:",
      h("pre", { className: "sample" }, "cbr setup"))]);
  }
  const key = JSON.stringify([kind, name]);
  if (!kind) {
    setupKey = key;
    return render(box, key + JSON.stringify([overview.repositories, overview.jobs.map((j) => [j.name, j.schedule, j.repository, j.copy_to, j.sources]), alertsText, people, waiting, invites, computers, computerLinks, Math.floor(Date.now() / 60000)]), setupHome);
  }
  if (setupKey === key) return;
  setupKey = key;
  box.dataset.key = key;
  box.replaceChildren(h("p", { className: "muted" }, "Loading…"));
  let page;
  try {
    providers ??= await api("setup/providers");
    page = kind === "storage" ? (name ? storageForm(name) : storageKinds())
      : kind === "job" ? await jobForm(name)
        : kind === "alerts" ? await alertForm() : kind === "person" ? personForm(name) : kind === "request" ? requestForm(name) : kind === "invite" ? inviteForm() : kind === "sign-up" ? await signUpForm() : kind === "computers" ? computersForm() : kind === "log" ? await auditPage() : [empty("Page not found", "Go back to Setup.")];
  } catch (e) {
    page = [h("p", { className: "notice bad" }, e.message)];
  }
  if (setupKey !== key) return; // another page was opened meanwhile
  box.replaceChildren(h("a", { className: "back", href: "#setup" }, "Setup"), ...page);
  box.querySelector("[autofocus]")?.focus();
}
const title = (t, about) => [h("h2", { className: "page-title" }, t), about && h("p", { className: "about" }, about)].filter(Boolean);

let alertsText = "";
async function loadAlertsText() {
  if (!overview?.manage) return;
  try {
    const a = await api("setup/alerts");
    alertsText = [a.email && `E-mail to ${a.email.to.join(", ")}`, a.webhook && "Webhook or chat"].filter(Boolean).join(" · ") || "Nobody is told when a backup fails";
  } catch { alertsText = ""; }
}

function setupHome() {
  const { jobs, repositories } = overview;
  const row = (name, sub, ...actions) => h("article", { className: "set-row" }, h("div", {}, h("h4", {}, name), h("p", { className: "muted" }, sub)), h("div", { className: "row" }, actions));
  const link = (href, label, name) => h("a", { className: "button", href, "aria-label": name && `${label} ${name}` }, label);
  const usedBy = (r) => jobs.filter((j) => j.repository === r.name || j.copy_to.includes(r.name)).map((j) => j.name);
  const head = (t, href, label, primary) => h("div", { className: "list-head" }, h("h2", {}, t), href && h("a", { className: "button" + (primary ? " primary" : ""), href }, label));
  const first = !repositories.length ? "storage" : !jobs.length ? "job" : null;
  return [
    ...title("Setup", first === "storage" ? "Start with a place to keep the backups. Then choose what to back up." : first === "job" ? "Storage is ready. Now choose what to back up." : null),
    head("Storage", "#setup/storage", "Add storage", first === "storage"),
    h("div", { className: "panel set-list" }, repositories.length ? repositories.map((r) => {
      const used = usedBy(r);
      return row(r.name, [BACKENDS[r.backend] || r.backend, used.length ? `used by ${used.join(", ")}` : "not used yet"].join(" · "),
        h("button", { type: "button", "aria-label": `Remove ${r.name}`, disabled: used.length > 0, title: used.length ? "Used by a job" : "", onclick: () => removeStorage(r.name) }, "Remove"));
    }) : empty("No storage yet", "A disk, a server, or a bucket in the cloud.")),
    head("Backup jobs", repositories.length > 0 && "#setup/job", "Add job", first === "job"),
    h("div", { className: "panel set-list" }, jobs.length ? jobs.map((j) => row(j.name, `${describeSchedule(j.schedule)} to ${[j.repository, ...j.copy_to].join(" and ")}`,
      link("#setup/job/" + part(j.name), "Change", j.name), h("button", { type: "button", "aria-label": `Delete ${j.name}`, onclick: () => removeJob(j.name) }, "Delete")))
      : empty("No jobs yet", repositories.length ? "A job says what to back up, when, and where to." : "Add storage first.")),
    head("Alerts"),
    h("div", { className: "panel set-list" }, row("E-mail and chat", alertsText, link("#setup/alerts", "Change", "alerts"))),
    head("People", "#setup/invite", "Invite someone"),
    h("div", { className: "panel set-list" }, peopleRows(row, link), row("New accounts", "Who can create an account on the sign-in page", link("#setup/sign-up", "Change", "new accounts")), row("Audit log", "Who signed in and what was changed", link("#setup/log", "Open", "audit log"))),
    head("Other computers", "#setup/computers", "Add computers"),
    h("div", { className: "panel set-list" }, computers.length || computerLinks.length ? computerRows(row) : empty("Only this computer so far", "Let others report here, and see the backups of all of them on one page.")),
  ];
}

async function removeStorage(name) {
  if (!await confirmBox(`Remove ${name}?`, "cbr forgets this place. The backups in it are not deleted, and you can add it again with its password.", "Remove")) return;
  try { await send("DELETE", "storage/" + part(name)); toast(`${name} removed`); } catch (e) { toast(e.message); }
  refresh();
}
async function removeJob(name) {
  if (!await confirmBox(`Delete the job ${name}?`, "It will not run any more. The backups it made stay and can still be restored.", "Delete")) return;
  try { await send("DELETE", "jobs/" + part(name)); toast(`${name} deleted`); location.hash = "setup"; } catch (e) { toast(e.message); }
  refresh();
}

// ---- storage -------------------------------------------------------------

function storageKinds() {
  const groups = [...new Set(providers.map((p) => p.group))];
  return [...title("Add storage", "Where should the backups go? Everything is encrypted on this computer first, so the provider cannot read it."),
    ...groups.map((g) => [h("h3", { className: "group" }, g), h("div", { className: "kinds" }, providers.filter((p) => p.group === g).map((p) =>
      h("a", { className: "panel kind", href: "#setup/storage/" + p.id }, p.name, p.lockable && h("small", {}, "Ransomware protection possible"))))]).flat()];
}

function storageForm(id) {
  const p = providers.find((x) => x.id === id);
  if (!p) return [empty("Unknown kind of storage", "Go back and choose one from the list.")];
  const taken = overview.repositories.map((r) => r.name);
  let suggestion = p.id === "fs" ? "disk" : p.id;
  for (let i = 2; taken.includes(suggestion); i++) suggestion = `${p.id}-${i}`;
  const name = text(suggestion);
  const inputs = {};
  const fields = p.fields.map((f) => {
    const input = f.secret ? secret() : p.id === "fs" ? null : text(f.key === "root" ? f.example : "", { placeholder: f.example });
    if (input) {
      inputs[f.key] = input;
      return field(f.required ? f.label : `${f.label} (optional)`, input, f.help);
    }
    const [box, browse] = folderInput("", { placeholder: f.example });
    inputs[f.key] = box;
    return field(f.label, box, f.help, browse);
  });
  const locked = p.lockable && tick("Object lock is on for this bucket", false, "The bucket then refuses to delete or change backups for a time, even with these keys. It has to be enabled at the provider first, with a default retention period.");
  const password = secret();
  const form = () => ({ name: name.value.trim(), provider: p.id, locked: !!locked && locked.box.checked, password: password.value || null,
    values: Object.fromEntries(Object.entries(inputs).map(([k, el]) => [k, el.value]).filter(([, v]) => v.trim())) });
  const el = formOf([
    group("How to get it", null, h("ol", { className: "steps" }, p.steps.map((s) => h("li", {}, withCode(s))))),
    group("Connection", null, ...fields, locked),
    group("Name and password", null, field("Name", name, "How this storage is called in cbr."),
      field("Password for the backups (optional)", password, "Leave it empty and cbr makes a strong one and shows it to you. If this place already has cbr backups, enter their password.")),
  ], [mainButton("Add storage"), h("button", { type: "button", onclick: () => el.busy("Testing…", async () => {
    const r = await send("POST", "storage/test", form());
    toast(r.existing ? "It works, and there are cbr backups in it already" : "It works: writing, reading and deleting are possible");
  }) }, "Test connection"), cancel("#setup/storage")],
  (f) => f.busy("Connecting…", async () => {
    const wanted = form();
    const r = await send("POST", "storage", wanted);
    await refresh();
    storageAdded(wanted.name, r);
  }));
  return [...title(p.name), el];
}

/** The password is shown once: this page must not go away by itself. */
function storageAdded(name, r) {
  const next = overview.jobs.length ? h("a", { className: "button primary", href: "#setup" }, "Done") : h("a", { className: "button primary", href: "#setup/job" }, "Choose what to back up");
  if (!r.new_password) {
    toast(r.existing ? `${name} added, with ${plural(r.snapshots, "backup")}` : `${name} added`);
    location.hash = overview.jobs.length ? "setup" : "setup/job";
    return;
  }
  const code = h("code", { className: "password" }, r.new_password);
  const seen = tick("I saved the password somewhere else than on this computer", false, null, () => { next.hidden = !seen.box.checked; });
  next.hidden = true;
  $("setup").replaceChildren(...title(`${name} is ready`), h("div", { className: "panel form-part" }, h("h3", {}, "Save this password now"),
    h("p", {}, "It opens the backups. If this computer is lost and you do not have it, nobody can restore them. It is not shown again."),
    h("div", { className: "row" }, code, h("button", { type: "button", onclick: () => copy(r.new_password, code, "Password copied") }, "Copy")), seen, h("div", { className: "row" }, next)));
  scrollTo(0, 0);
}

// ---- jobs ----------------------------------------------------------------

const DATABASES = {
  postgresql: ["PostgreSQL", ["host", "port", "user", "password", "database"]], mysql: ["MySQL", ["host", "port", "user", "password", "database"]],
  mariadb: ["MariaDB", ["host", "port", "user", "password", "database"]], mongodb: ["MongoDB", ["host", "port", "user", "password", "database"]],
  redis: ["Redis", ["host", "port", "user", "password"]], sqlite: ["SQLite", ["path"]],
  mssql: ["SQL Server", ["host", "port", "user", "password", "database", "staging_dir"]], hana: ["SAP HANA", ["host", "port", "user_key", "user", "password", "database", "staging_dir"]],
};
const DB_FIELDS = { host: ["Host", "localhost"], port: ["Port", "Default"], user: ["User", ""], password: ["Password", ""], database: ["Database", "All"],
  path: ["Database file", "/srv/app/data.db"], user_key: ["hdbuserstore key", ""], staging_dir: ["Folder for backup files", "/hana/backup/cbr"] };

function databaseRow(remove) {
  const kind = select(Object.entries(DATABASES).map(([k, [name]]) => [k, name]), "postgresql");
  const inputs = Object.fromEntries(Object.entries(DB_FIELDS).map(([k, [, example]]) => [k, k === "password" ? secret() : text("", { placeholder: example, inputMode: k === "port" ? "numeric" : null })]));
  const boxes = Object.fromEntries(Object.entries(DB_FIELDS).map(([k, [label]]) => [k, field(label, inputs[k])]));
  const show = () => { for (const k in boxes) boxes[k].hidden = !DATABASES[kind.value][1].includes(k); };
  kind.addEventListener("change", show);
  show();
  const el = h("div", { className: "db" }, field("Database server", kind), Object.values(boxes), h("button", { type: "button", onclick: () => remove(el) }, "Remove"));
  el.value = () => {
    const out = { type: kind.value };
    for (const k of DATABASES[kind.value][1]) {
      const v = k === "password" ? inputs[k].value : inputs[k].value.trim();
      if (v) out[k] = k === "port" ? Number(v) : v;
    }
    if (Number.isNaN(out.port)) throw new Error("The port of a database must be a number.");
    return out;
  };
  return el;
}

const HYPERVISORS = {
  vsphere: ["VMware vSphere or ESXi", ["server", "user", "password", "insecure"], "Machines keep running. cbr takes a snapshot, copies the disks and deletes the snapshot again. The account needs the rights to do that; free ESXi licences do not allow it."],
  hyperv: ["Microsoft Hyper-V", ["staging_dir"], "cbr must run on the Hyper-V host itself, as administrator. Each machine is exported to this folder first and deleted from it afterwards."],
  proxmox: ["Proxmox VE", [], "cbr must run on the Proxmox node itself, as root. It reads the machines and containers of that node."],
};

/** One hypervisor, with all of its machines or some. */
function guestRow(remove) {
  const kind = select(Object.entries(HYPERVISORS).map(([k, [name]]) => [k, name]), "vsphere");
  const input = { server: text("", { placeholder: "vcenter.example.com" }), user: text("", { placeholder: "backup@vsphere.local" }), password: secret(),
    staging_dir: text("", { placeholder: "D:\\cbr-export" }) };
  const insecure = tick("Accept any certificate", false, "Needed when the server has the certificate it was installed with. Only in a network you trust: someone in between could read the password. Safer: set ca_file in the config file.");
  const boxes = { server: field("Server", input.server), user: field("User", input.user), password: field("Password", input.password), insecure, staging_dir: field("Folder for exports", input.staging_dir, "With room for the largest machine.") };
  const help = h("p", { className: "help" });
  const every = tick("All machines, also ones added later", true, null, () => { some.hidden = every.box.checked; });
  const list = h("div", { className: "machines" }, h("p", { className: "help" }, "List the machines to choose from them."));
  const picked = new Set();
  const connection = () => {
    const out = { type: kind.value };
    for (const k of HYPERVISORS[kind.value][1]) {
      if (k === "insecure") out[k] = insecure.box.checked;
      else out[k] = k === "password" ? input[k].value : input[k].value.trim();
    }
    return out;
  };
  const load = h("button", { type: "button", onclick: async () => {
    load.disabled = true;
    list.replaceChildren(h("p", { className: "help" }, "Asking for the machines…"));
    try {
      const found = await send("POST", "guests", connection());
      list.replaceChildren(...found.map((g) => tick(g.name, picked.has(g.name), `${g.running ? "Running" : "Off"}${g.size ? `, ${bytes(g.size)}` : ""}`,
        (e) => { if (e.target.checked) picked.add(g.name); else picked.delete(g.name); })));
      if (!found.length) list.replaceChildren(h("p", { className: "help" }, "There are no machines that this account can see."));
    } catch (e) {
      list.replaceChildren(h("p", { className: "error" }, e.message));
    }
    load.disabled = false;
  } }, "List machines");
  const some = h("div", { className: "stack" }, h("div", { className: "row" }, load), list);
  some.hidden = true;
  const show = () => {
    const [, fields, about] = HYPERVISORS[kind.value];
    for (const k in boxes) boxes[k].hidden = !fields.includes(k);
    help.textContent = about;
    picked.clear();
    list.replaceChildren(h("p", { className: "help" }, "List the machines to choose from them."));
  };
  kind.addEventListener("change", show);
  show();
  const el = h("div", { className: "db guests" }, field("Where they run", kind), help, Object.values(boxes), every, some, h("button", { type: "button", onclick: () => remove(el) }, "Remove"));
  el.value = () => {
    if (!every.box.checked && !picked.size) throw new Error("Choose at least one virtual machine, or all.");
    return { ...connection(), machines: every.box.checked ? [] : [...picked] };
  };
  return el;
}

async function jobForm(existing) {
  const repos = overview.repositories.map((r) => r.name);
  if (!repos.length) return [empty("Add storage first", "A job needs a place for its backups.")];
  const job = existing ? await api("setup/jobs/" + part(existing)) : {
    repository: repos[0], copy_to: [], sources: [], databases: [], guests: [], exclude: [], schedule: "0 2 * * *", drill_schedule: "0 14 1 * *",
    boot_test: { on: false }, retention: { keep_daily: 7, keep_weekly: 4, keep_monthly: 12 }, catch_up: true, retries: 2, max_age_hours: 0, others: 0 };
  const name = text(existing || "", { placeholder: "documents", autofocus: !existing });

  const folders = h("div", { className: "stack" });
  const addFolder = (value = "") => {
    const [box, browse] = folderInput(value, { placeholder: overview.windows ? "C:\\Users\\me\\Documents" : "/home/me/Documents", "aria-label": "Folder to back up" });
    const row = h("div", { className: "row" }, box, browse, h("button", { type: "button", "aria-label": "Remove this folder", onclick: () => row.remove() }, "Remove"));
    row.box = box;
    folders.append(row);
  };
  (job.sources.length ? job.sources : existing ? [] : [""]).forEach((s) => addFolder(s));

  const databases = h("div", { className: "stack" });
  const removeRow = (el) => el.remove();
  for (const d of job.databases) {
    const row = h("div", { className: "row kept" }, h("b", {}, d.label), h("button", { type: "button", onclick: () => row.remove() }, "Remove"));
    row.value = () => ({ keep: d.keep });
    databases.append(row);
  }
  const guests = h("div", { className: "stack" });
  for (const g of job.guests) {
    const row = h("div", { className: "row kept" }, h("b", {}, g.label), h("button", { type: "button", onclick: () => row.remove() }, "Remove"));
    row.value = () => ({ type: g.type, keep: g.keep });
    guests.append(row);
  }
  const exclude = h("textarea", { rows: 3, value: job.exclude.join("\n"), spellcheck: false, placeholder: "**/node_modules\n**/*.tmp" });

  const copies = h("div", { className: "stack" });
  const main = select(repos.map((r) => [r, r]), job.repository, { onchange: () => showCopies() });
  const picked = new Set(job.copy_to);
  const showCopies = () => copies.replaceChildren(...repos.filter((r) => r !== main.value).map((r) => tick(r, picked.has(r), null, (e) => { if (e.target.checked) picked.add(r); else picked.delete(r); })));
  showCopies();

  const schedule = scheduleInput("Back up", job.schedule, "Only by hand");
  const drill = scheduleInput("Test a restore", job.drill_schedule, "Never");
  const bootPort = text(job.boot_test?.port ?? "", { inputMode: "numeric", placeholder: "For example 22, 80 or 3389" });
  const bootMore = field("Port that must answer (optional)", bootPort, "Without a port, cbr only takes a picture of the screen, and you decide whether the machine really started.");
  const boot = tick("Also start the virtual machines", !!job.boot_test?.on, "With QEMU on this computer, cut off from every network. The backup is not changed.", () => { bootMore.hidden = !boot.box.checked; });
  bootMore.hidden = !job.boot_test?.on;
  const catchUp = tick("Catch up after downtime", job.catch_up, "If the computer was off at the time of a backup, it runs as soon as cbr starts.");
  const retries = h("input", { type: "number", min: 0, max: 99, value: job.retries });
  const maxAge = h("input", { type: "number", min: 0, max: 87600, value: job.max_age_hours });
  const keep = Object.fromEntries([["keep_last", "Newest"], ["keep_daily", "Daily"], ["keep_weekly", "Weekly"], ["keep_monthly", "Monthly"], ["keep_yearly", "Yearly"]]
    .map(([k, label]) => [k, [label, h("input", { type: "number", min: 0, max: 9999, value: job.retention[k] ?? 0 })]]));

  const read = () => {
    const retention = Object.fromEntries(Object.entries(keep).map(([k, [label, el]]) => {
      if (!/^\d+$/.test(el.value || "0")) throw new Error(`${label} backups to keep must be a number.`);
      return [k, Number(el.value || 0)];
    }));
    if (job.retention.keep_hourly) retention.keep_hourly = job.retention.keep_hourly;
    if (!/^\d+$/.test(retries.value || "0")) throw new Error("How often to try again must be a number.");
    if (!/^\d+$/.test(maxAge.value || "0")) throw new Error("The oldest allowed backup must be a number of hours.");
    const out = {
      repository: main.value, copy_to: [...picked].filter((r) => r !== main.value && repos.includes(r)),
      sources: [...folders.children].map((r) => r.box.value.trim()).filter(Boolean),
      databases: [...databases.children].map((r) => r.value()), guests: [...guests.children].map((r) => r.value()), exclude: exclude.value.split("\n").map((s) => s.trim()).filter(Boolean),
      schedule: schedule.value(), drill_schedule: drill.value(), retention, catch_up: catchUp.box.checked, retries: Number(retries.value || 0), max_age_hours: Number(maxAge.value || 0) };
    if (job.boot_test) {
      const port = bootPort.value.trim();
      if (boot.box.checked && port && !(/^\d+$/.test(port) && port > 0 && port < 65536)) throw new Error("The port that must answer is a number from 1 to 65535.");
      out.boot_test = { on: boot.box.checked, port: boot.box.checked && port ? Number(port) : null };
    }
    if (!out.sources.length && !out.databases.length && !out.guests.length && !job.others) throw new Error("Choose a folder, a database or virtual machines to back up.");
    return out;
  };
  const save = (f, run) => f.busy("Saving…", async () => {
    const body = read();
    const called = name.value.trim();
    if (!called) throw new Error("Give the job a name.");
    await send(existing ? "PUT" : "POST", "jobs/" + part(called), body);
    if (run) await api(`jobs/${part(called)}/run`, { method: "POST" });
    toast(run ? `${called} saved, first backup started` : `${called} saved`);
    await refresh();
    location.hash = "job/" + part(called);
  });
  const el = formOf([
    existing ? null : group("Name", null, field("Name of the job", name)),
    group("What to back up", null, h("h4", {}, "Folders"), folders, h("button", { type: "button", onclick: () => addFolder() }, "Add folder"),
      h("h4", {}, "Databases"), h("p", { className: "help" }, "Copying the files of a running database gives a broken backup. Add it here instead. Its backup tool, such as pg_dump, must be installed on this computer."),
      databases, h("button", { type: "button", onclick: () => databases.append(databaseRow(removeRow)) }, "Add database"),
      h("h4", {}, "Virtual machines"), h("p", { className: "help" }, "Whole machines from VMware, Hyper-V or Proxmox, without installing anything in them."),
      guests, h("button", { type: "button", onclick: () => guests.append(guestRow(removeRow)) }, "Add virtual machines"),
      h("details", { open: job.exclude.length > 0 }, h("summary", {}, "Leave something out"), field("Patterns, one per line", exclude, "** stands for any folders, * for part of a name.")),
      job.others > 0 && h("p", { className: "help" }, `This job also has ${plural(job.others, "disk image or KVM machine", "disk images or KVM machines")}. Change those in the config file.`)),
    group("Where to", null, field("Main storage", main), repos.length > 1 ? h("fieldset", {}, h("legend", {}, "Also copy to"), copies)
      : h("p", { className: "help" }, "Add a second storage to keep a copy somewhere else. One of them should be away from this computer.")),
    group("When", null, schedule, drill, h("p", { className: "help" }, "The test restores the newest backup to a scratch folder, checks every file, and deletes it again."),
      job.boot_test ? [boot, bootMore] : h("p", { className: "help" }, "This job starts some of its machines as a test. Change that in the config file."), catchUp,
      field("If a backup fails, try again this many times", retries, "cbr waits 10 minutes before each try, and tells you only if the last one fails too."),
      field("Tell me when the newest backup is older than (hours)", maxAge, "Whatever the reason, also when nothing ran at all. For a daily backup, 30 is a good choice. 0 means never.")),
    group("How long to keep", "Old backups are removed when none of these rules keeps them. All at 0 keeps everything.",
      h("div", { className: "numbers" }, Object.values(keep).map(([label, input]) => field(label, input)))),
  ].filter(Boolean), [mainButton(existing ? "Save changes" : "Save and back up now"), !existing && h("button", { type: "button", onclick: () => save(el, false) }, "Save only"), cancel(existing ? "#job/" + part(existing) : "#setup")].filter(Boolean),
  (f) => save(f, !existing));
  return [...title(existing ? `Change ${existing}` : "Add a backup job"), el];
}

// ---- alerts --------------------------------------------------------------

async function alertForm() {
  const a = await api("setup/alerts");
  const m = a.email || { server: "", port: null, security: "starttls", username: "", from: "", to: [], on: "problems", report_schedule: "0 8 * * MON" };
  const ON = [["problems", "Only warnings and failures"], ["always", "Every result"]];
  const useMail = tick("Send e-mail", !!a.email, null, () => { mail.hidden = !useMail.box.checked; });
  const f = {
    server: text(m.server, { placeholder: "smtp.gmail.com" }), port: text(m.port ?? "", { placeholder: "Default", inputMode: "numeric" }),
    security: select([["starttls", "STARTTLS (port 587)"], ["tls", "TLS (port 465)"], ["none", "None: only for a server on this network"]], m.security),
    username: text(m.username), password: secret({ placeholder: m.has_password ? "Unchanged" : "" }),
    from: text(m.from, { placeholder: "backup@example.com" }), to: text(m.to.join(", "), { placeholder: "me@example.com, team@example.com" }), on: select(ON, m.on) };
  const report = scheduleInput("Send a summary", m.report_schedule, "Never");
  const mail = h("div", { className: "stack" }, field("Mail server", f.server), field("Encryption", f.security), field("Port (optional)", f.port), field("User (optional)", f.username),
    field("Password (optional)", f.password, "For Gmail and similar, make an app password in the account's security settings."), field("From", f.from), field("To", f.to, "Separate several addresses with commas."),
    field("Which results", f.on), report);
  mail.hidden = !a.email;
  const url = secret({ placeholder: a.webhook ? "Unchanged" : "https://hooks.slack.com/services/…" });
  const hookOn = select(ON, a.webhook_on);
  const noHook = a.webhook && tick("Switch the webhook off", false);
  const save = async () => {
    const port = f.port.value.trim();
    if (port && !/^\d+$/.test(port)) throw new Error("The port must be a number.");
    await send("PUT", "alerts", {
      webhook_url: noHook && noHook.box.checked ? "" : url.value.trim() || null, webhook_on: hookOn.value,
      email: useMail.box.checked ? { server: f.server.value, port: port ? Number(port) : null, security: f.security.value, username: f.username.value || null, password: f.password.value || null,
        from: f.from.value, to: f.to.value.split(",").map((s) => s.trim()).filter(Boolean), on: f.on.value, report_schedule: report.value() } : null });
    await loadAlertsText();
  };
  const el = formOf([
    group("E-mail", null, useMail, mail),
    group("Chat or webhook", "Works with incoming webhooks of Slack, Microsoft Teams, Discord and Google Chat. Any other address gets the result as JSON.", field("Address", url), field("Which results", hookOn), noHook),
  ], [mainButton("Save"), h("button", { type: "button", onclick: () => el.busy("Sending…", async () => { await save(); await send("POST", "alerts/test"); toast("Test sent. Look for it in your inbox or chat."); }) }, "Save and send a test"), cancel()],
  (form) => form.busy("Saving…", async () => { await save(); toast("Alerts saved"); location.hash = "setup"; }));
  return [...title("Alerts", "Hear about a failed backup before you need it."), el];
}

// ---- restore and download ------------------------------------------------

async function restoreHere(button) {
  button.disabled = true;
  try {
    const body = { repository: restore.repo, snapshot: restore.snap.id, paths: [...restore.picked].sort(), target: restore.target };
    await api("restore", { method: "POST", body: JSON.stringify(body) });
    toast("Restore started");
    refresh();
  } catch (e) {
    toast(e.message);
  }
  button.disabled = false;
}

const downloadFile = (entry, button) => saveFile(`repositories/${part(restore.repo)}/snapshots/${restore.snap.id}/download?path=${part(entry.path)}`, entry.name.split("/").at(-1), button);

/** The token goes in a header, so a plain link would not work. */
async function saveFile(url, name, button) {
  button.disabled = true;
  try {
    const res = await fetch("api/" + url, { headers: { "X-CBR": "1", Authorization: "Bearer " + localStorage.getItem(TOKEN) } });
    if (!res.ok) throw new Error((await res.json().catch(() => ({}))).error || `the server answered ${res.status}`);
    const link = h("a", { href: URL.createObjectURL(await res.blob()), download: name });
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 60000);
  } catch (e) {
    toast(`Could not download ${name}: ${e.message}`);
  }
  button.disabled = false;
}

// ---- machines in a backup ------------------------------------------------

const machineUrl = (snap, what, params) => `repositories/${part(restore.repo)}/snapshots/${snap.id}/machines${what}?${new URLSearchParams(params)}`;
const KINDS = { vsphere: "VMware", hyperv: "Hyper-V", proxmox: "Proxmox", machines: "KVM", disks: "Disk image" };

async function loadMachines(snap) {
  const list = await api(machineUrl(snap, "", {})).catch(() => []);
  const box = $("machines");
  if (!box || restore.snap !== snap || !list.length) return;
  box.hidden = false;
  box.replaceChildren(h("h3", {}, list.every((m) => m.kind === "disks") ? "Disk images in this backup" : "Machines in this backup"), ...list.map((m) => h("div", { className: "machine" },
    h("div", {}, h("b", {}, m.name), h("span", { className: "help" }, m.complete ? KINDS[m.kind] : `${KINDS[m.kind]}, not complete: use an older backup`)),
    m.complete && h("div", { className: "row" },
      m.readable && h("button", { type: "button", "aria-label": `Open the files of ${m.name}`, onclick: () => openMachine(snap, m) }, "Open files"),
      m.restorable && h("button", { type: "button", "aria-label": `Restore the machine ${m.name}`, onclick: () => restoreMachine(snap, m) }, "Restore machine")))));
}

function dialog(title, ...content) {
  const el = h("dialog", { className: "wide", "aria-label": title }, h("div", { className: "dialog-head" }, h("h2", {}, title), h("button", { type: "button", onclick: () => el.close() }, "Close")), ...content);
  el.addEventListener("close", () => el.remove());
  document.body.append(el);
  el.showModal();
  return el;
}

/** Files inside the disks of a machine. */
function openMachine(snap, m) {
  const crumbs = h("div", { className: "crumbs" });
  const box = h("div", { className: "machine-files" });
  dialog(`Files of ${m.name}`, crumbs, box);
  let wanted;
  const show = async (path) => {
    wanted = path;
    const parts = path.split("/").filter(Boolean);
    crumbs.replaceChildren(h("button", { type: "button", className: "link", onclick: () => show("") }, "Volumes"),
      ...parts.flatMap((p, i) => [h("span", {}, "/"), i === parts.length - 1 ? h("span", { "aria-current": "location" }, p)
        : h("button", { type: "button", className: "link", onclick: () => show(parts.slice(0, i + 1).join("/")) }, p)]));
    const wait = setTimeout(() => box.replaceChildren(h("p", { className: "help" }, "Reading the backup…")), 200);
    let rows;
    try {
      const r = await api(machineUrl(snap, "/files", { machine: m.path, path }));
      if (r.volumes) {
        rows = r.volumes.length ? r.volumes.map((v) => row(v.readable && h("button", { type: "button", className: "link", onclick: () => show(v.name) }, v.name), v.name, v.about, bytes(v.size)))
          : [h("p", { className: "help" }, "There is no file system on its disks that cbr knows. Restore the machine instead.")];
      } else {
        rows = r.entries.map((e) => {
          const at = `${path}/${e.name}`;
          return row(e.kind === "dir" && h("button", { type: "button", className: "link", onclick: () => show(at) }, e.name + "/"), e.name,
            e.mtime ? new Date(e.mtime * 1000).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" }) : "", e.kind === "file" ? bytes(e.size) : e.kind === "symlink" ? "Link" : "",
            e.kind === "file" && h("button", { type: "button", "aria-label": `Download ${e.name}`, onclick: (ev) => saveFile(machineUrl(snap, "/download", { machine: m.path, path: at }), e.name, ev.currentTarget) }, "Download"));
        });
        if (!rows.length) rows = [h("p", { className: "help" }, "This folder is empty.")];
        if (r.total > r.entries.length) rows.push(h("p", { className: "help" }, `The first ${r.entries.length} of ${r.total}. Use cbr vm-files for the rest.`));
      }
    } catch (e) {
      rows = [h("p", { className: "error", role: "alert" }, e.message)];
    }
    clearTimeout(wait);
    if (wanted === path) box.replaceChildren(...rows);
  };
  const row = (link, name, about, size, action) => h("div", { className: "machine-row" }, link || h("span", {}, name), h("span", { className: "help" }, about), h("span", { className: "help" }, size), action || h("span", {}));
  show("");
}

/** Create a VMware machine from the backup. */
async function restoreMachine(snap, m) {
  const name = text(`${m.name}-restored`);
  const status = h("p", { className: "help" }, "Asking the server where it can go…");
  const el = dialog(`Restore ${m.name}`, h("p", {}, `This makes a new machine from the backup of ${new Date(snap.time).toLocaleString()}. It stays switched off, and no existing machine is changed.`), status);
  let p;
  try {
    p = await api(machineUrl(snap, "/places", { machine: m.path }));
  } catch (e) {
    status.className = "error";
    status.textContent = e.message;
    return;
  }
  const choice = (list) => select(list.map((x) => [x, x]), list[0]);
  const f = { datacenter: choice(p.datacenters), pool: choice(p.pools), datastore: choice(p.datastores), network: select([["", "The same as before"], ...p.networks.map((n) => [n, n])], "") };
  const problem = h("p", { className: "error", role: "alert" });
  const go = h("button", { type: "submit", className: "primary" }, "Restore machine");
  status.replaceWith(h("form", { className: "stack", onsubmit: async (e) => {
    e.preventDefault();
    go.disabled = true;
    problem.textContent = "";
    try {
      await api("restore-machine", { method: "POST", body: JSON.stringify({ repository: restore.repo, snapshot: snap.id, machine: m.path, name: name.value.trim(),
        datacenter: f.datacenter.value, pool: f.pool.value, datastore: f.datastore.value, network: f.network.value || null }) });
      el.close();
      toast("Restore started. Follow it under Activity.");
      refresh();
    } catch (err) {
      problem.textContent = err.message;
      go.disabled = false;
    }
  } }, field("Name of the new machine", name), p.datacenters.length > 1 && field("Datacenter", f.datacenter), field("Cluster or host", f.pool), field("Datastore", f.datastore),
    field("Network, if the old one is missing there", f.network), problem, h("div", { className: "row" }, go)));
}

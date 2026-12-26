"use strict";

// ---- helpers -------------------------------------------------------------

const $ = (id) => document.getElementById(id);

/** Create an element. Text always goes in as text nodes, so data can never become markup. */
function h(tag, props, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k in el && k !== "list") el[k] = v;
    else el.setAttribute(k, v);
  }
  el.append(...children.flat().filter((c) => c != null && c !== false));
  return el;
}

const ICONS = {
  success: ["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18", "m8 12.3 2.8 2.7L16 9.5"],
  warning: ["M12 4 2.8 20h18.4z", "M12 10v4.5M12 17.2v.1"],
  failed: ["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18", "m9 9 6 6M15 9l-6 6"],
  running: ["M12 3a9 9 0 1 1-9 9"],
  never: ["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18", "M8.5 12h7"],
  dir: ["M3 6.5h6l2 2.5h10v10H3z"],
  file: ["M6 3h8l4 4v14H6z", "M14 3v4h4"],
  symlink: ["M10 14a4 4 0 0 0 6 .4l2.5-2.5a4 4 0 0 0-5.7-5.7L11.5 7.5", "M14 10a4 4 0 0 0-6-.4L5.5 12.1a4 4 0 0 0 5.7 5.7l1.3-1.3"],
};
function icon(name) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  const attrs = { viewBox: "0 0 24 24", fill: "none", stroke: "currentColor", "stroke-width": 2,
    "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true" };
  for (const [k, v] of Object.entries(attrs)) svg.setAttribute(k, v);
  for (const d of ICONS[name]) {
    const p = document.createElementNS(ns, "path");
    p.setAttribute("d", d);
    svg.append(p);
  }
  if (name === "running") svg.classList.add("spin");
  return svg;
}

const LABELS = { success: "Success", warning: "Warning", failed: "Failed", running: "Running", never: "Never run" };
const PHASES = { "pre-command": "Running pre-command", backup: "Backing up", retention: "Removing old snapshots",
  check: "Verifying the repository", copy: "Copying to other repositories", "post-command": "Running post-command" };
const status = (s) => h("span", { className: "status " + s }, icon(s), LABELS[s]);

const number = (n) => (n == null ? "–" : n.toLocaleString());
const plural = (n, one, many = one + "s") => `${number(n)} ${n === 1 ? one : many}`;
function bytes(n) {
  if (n == null) return "–";
  const units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return `${i && n < 100 ? n.toFixed(1) : Math.round(n)} ${units[i]}`;
}
function when(t) {
  const d = new Date(t);
  const year = d.getFullYear() === new Date().getFullYear() ? undefined : "numeric";
  return d.toLocaleString(undefined, { year, month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}
function relative(t) {
  const s = Math.round((new Date(t) - Date.now()) / 1000);
  const a = Math.abs(s);
  if (a < 45) return s > 0 ? "in a moment" : "just now";
  const [n, unit] = a < 5400 ? [a / 60, "minute"] : a < 129600 ? [a / 3600, "hour"] : [a / 86400, "day"];
  const text = plural(Math.round(n), unit);
  return s > 0 ? "in " + text : text + " ago";
}
function seconds(s) {
  if (s < 0.1) return "< 0.1 s";
  if (s < 10) return s.toFixed(1) + " s";
  if (s < 60) return Math.round(s) + " s";
  if (s < 3600) return `${Math.floor(s / 60)} min ${Math.floor(s % 60)} s`;
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
}
const duration = (r) => seconds((new Date(r.finished) - new Date(r.started)) / 1000);

function toast(msg) {
  $("toast").textContent = msg;
  $("toast").classList.add("show");
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => $("toast").classList.remove("show"), 4000);
}

/** Replace the children of `box` only when `key` changed; keeps keyboard focus and scrolling. */
function render(box, key, build) {
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  const focused = box.contains(document.activeElement) ? document.activeElement.dataset.focus : null;
  box.replaceChildren(...[build()].flat().filter(Boolean));
  if (focused) box.querySelector(`[data-focus="${CSS.escape(focused)}"]`)?.focus({ preventScroll: true });
}
const empty = (title, text) => h("div", { className: "empty" }, h("strong", {}, title), text);

// ---- server --------------------------------------------------------------

const TOKEN = "cbr-token";
let signingIn = null;

function signIn(message) {
  signingIn ??= new Promise((resolve) => {
    const dialog = $("login");
    $("login-error").textContent = message;
    $("token").value = "";
    dialog.oncancel = (e) => e.preventDefault(); // nothing to see without a token
    dialog.querySelector("form").onsubmit = (e) => {
      e.preventDefault();
      localStorage.setItem(TOKEN, $("token").value.trim());
      dialog.close();
      signingIn = null;
      resolve();
    };
    dialog.showModal();
  });
  return signingIn;
}

async function api(path, options = {}) {
  for (;;) {
    const token = localStorage.getItem(TOKEN);
    const headers = { "X-CBR": "1" };
    if (token) headers.Authorization = "Bearer " + token;
    let res;
    try {
      res = await fetch("api/" + path, { ...options, headers });
    } catch {
      throw new Error("the cbr daemon is not reachable");
    }
    if (res.status === 401) {
      // Another request may have signed in with a new token meanwhile.
      if (localStorage.getItem(TOKEN) === token) await signIn(token ? "That token was not accepted." : "");
      continue;
    }
    $("signout").hidden = !token;
    const body = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(body.error || `the server answered ${res.status}`);
    return body;
  }
}

// ---- jobs ----------------------------------------------------------------

let overview = null;
const stateOf = (j) => (j.running_since ? "running" : j.last ? j.last.status : "never");

const CHECK = "check:";
const jobTitle = (name) => (name.startsWith(CHECK) ? `Check of ${name.slice(CHECK.length)}` : name);

function healthOf(jobs, repos) {
  const damaged = repos.filter((r) => r.last_check?.status === "failed");
  if (damaged.length) return ["failed", damaged.length === 1 ? `Repository ${damaged[0].name} needs attention` : `${damaged.length} repositories need attention`, "Its last check failed. Details are listed with the repository."];
  const failed = jobs.filter((j) => stateOf(j) === "failed").length;
  const warned = jobs.filter((j) => stateOf(j) === "warning" || (j.missed && stateOf(j) !== "failed")).length;
  const running = jobs.filter((j) => j.running_since).length;
  const never = jobs.filter((j) => stateOf(j) === "never").length;
  if (failed) return ["failed", `${plural(failed, "backup job")} failed`, "See the message below, fix the cause and run the job again."];
  if (warned) return ["warning", `${plural(warned, "job needs", "jobs need")} attention`, "Details are listed with each job."];
  if (running) return ["running", `${plural(running, "backup")} running`, "No problems so far."];
  if (never === jobs.length) return ["never", "Ready for the first backup", "Run a job now, or wait for its schedule."];
  if (never) return ["never", `${plural(never, "job has", "jobs have")} not run yet`, "All other backups are up to date."];
  return ["success", "All backups are healthy", "Every job succeeded on its last run."];
}

function renderHealth(jobs, repos) {
  if (!jobs.length) return render($("health"), "none", () => null);
  const [state, title, text] = healthOf(jobs, repos);
  const newest = jobs.map((j) => j.last_backup?.finished).filter(Boolean).sort().at(-1);
  const next = jobs.map((j) => j.next_run).filter(Boolean).sort((a, b) => new Date(a) - new Date(b))[0];
  const size = jobs.reduce((sum, j) => sum + (j.last_backup?.stats?.total_bytes || 0), 0);
  const figures = [
    ["Protected data", bytes(size)],
    ["Last backup", newest ? relative(newest) : "–"],
    ["Next run", next ? relative(next) : "Not scheduled"],
  ];
  render($("health"), JSON.stringify([state, title, figures]), () => [
    h("div", { className: "say " + state }, icon(state), h("div", {}, h("h2", {}, title), h("p", {}, text))),
    h("dl", { className: "figures" }, figures.map(([k, v]) => h("div", {}, h("dt", {}, k), h("dd", {}, v)))),
  ]);
}

function strip(j) {
  const size = 14;
  const describe = (r) => [`${LABELS[r.status]} · ${when(r.started)}`,
    r.stats ? `${bytes(r.stats.stored_bytes)} uploaded in ${duration(r)}` : `Took ${duration(r)}`, r.messages[0]].filter(Boolean).join("\n");
  const count = (s) => j.recent.filter((r) => r.status === s).length;
  const label = j.recent.length
    ? `Last ${plural(j.recent.length, "run")}: ${count("success")} successful, ${count("warning")} with warnings, ${count("failed")} failed`
    : "No runs yet";
  return h("div", { className: "strip", role: "img", "aria-label": label },
    Array.from({ length: size - j.recent.length }, () => h("i")),
    j.recent.map((r) => h("i", { className: r.status, "data-tip": describe(r) })));
}

function runningBox(j) {
  const p = j.progress;
  const elapsed = seconds((Date.now() - new Date(j.running_since)) / 1000);
  const known = p?.phase === "backup" && p.expected_bytes;
  const share = known ? Math.min(p.bytes / p.expected_bytes, 0.99) : null;
  return h("div", { className: "extra running" },
    h("div", { className: "line" },
      h("span", {}, PHASES[p?.phase] || "Starting"),
      h("span", {}, [p?.files ? plural(p.files, "file") : null, p?.bytes ? bytes(p.bytes) + " checked" : null,
        p?.uploaded_bytes ? bytes(p.uploaded_bytes) + " uploaded" : null, elapsed].filter(Boolean).join(" · "))),
    known && h("progress", { max: 1, value: share, "aria-label": "Estimated progress compared with the previous backup" }));
}

function jobRow(j) {
  const state = stateOf(j);
  const fact = (label, value, title) => h("div", { className: "fact", title: title || "" }, h("span", {}, label), h("b", {}, value));
  let extra = null;
  if (j.running_since) extra = runningBox(j);
  else if (j.last?.messages.length && state !== "success") extra = h("div", { className: "extra " + state }, j.last.messages.join("\n"));
  const target = [j.repository, ...j.copy_to].join(" → ");
  return h("article", { className: "job" },
    h("div", { className: "who" },
      h("h3", {}, j.name),
      h("div", { className: "sub" }, `${j.sources.join(", ")} to ${target}`)),
    h("div", { className: "state" }, status(state), strip(j)),
    fact("Last backup", j.last_backup ? relative(j.last_backup.finished) : "None yet", j.last_backup && when(j.last_backup.finished)),
    fact("Next run", j.next_run ? relative(j.next_run) : j.schedule ? "Never" : "Manual only", j.next_run && `${when(j.next_run)} (${j.schedule})`),
    fact("Size", bytes(j.last_backup?.stats?.total_bytes)),
    h("div", { className: "act" },
      h("button", { type: "button", "aria-disabled": String(!!j.running_since), "data-focus": "run-" + j.name, "aria-label": `Run ${j.name} now`,
        onclick: (e) => runJob(j.name, e.currentTarget) }, j.running_since ? "Running" : "Run now")),
    extra,
    j.missed && h("div", { className: "extra warning" },
      "A scheduled run was missed, probably because cbr or this computer was off. Run it now, or set catch_up = true for this job."));
}

function renderJobs(jobs) {
  const box = $("job-list");
  // Relative times change by the minute, a running job all the time.
  const tick = jobs.some((j) => j.running_since) ? Date.now() : Math.floor(Date.now() / 30000);
  render(box, tick + JSON.stringify(jobs), () => jobs.length
    ? jobs.map(jobRow)
    : empty("No jobs configured", "Add a [jobs.name] section to the config file and restart the daemon."));
}

const checkState = (r) => (r.checking_since ? "running" : r.last_check ? r.last_check.status : "never");

function repoRow(r) {
  const state = checkState(r);
  const [summary] = r.last_check?.messages || [];
  const fact = (label, value, title) => h("div", { className: "fact", title: title || "" }, h("span", {}, label), h("b", {}, value));
  const label = { success: "Verified", warning: "Incomplete", failed: "Check failed", running: "Checking", never: "Not checked" }[state];
  return h("article", { className: "job repo" },
    h("div", { className: "who" }, h("h3", {}, r.name), h("div", { className: "sub" }, r.backend)),
    h("div", { className: "state" }, h("span", { className: "status " + state }, icon(state), label)),
    fact("Last check", r.last_check ? relative(r.last_check.finished) : "None yet", r.last_check && when(r.last_check.finished)),
    fact("Next check", r.next_check ? relative(r.next_check) : "Manual only", r.next_check && when(r.next_check)),
    h("div", { className: "act" }, h("button", { type: "button", "aria-disabled": String(!!r.checking_since), "data-focus": "check-" + r.name,
      "aria-label": `Check ${r.name} now`, onclick: (e) => checkRepo(r.name, e.currentTarget) }, r.checking_since ? "Checking" : "Check now")),
    summary && ["failed", "warning"].includes(state) && h("div", { className: "extra " + state }, summary));
}

function renderRepos(repos) {
  render($("repos"), Math.floor(Date.now() / 30000) + JSON.stringify(repos), () => repos.length
    ? [h("h2", {}, "Repositories"), h("div", { className: "jobs" }, repos.map(repoRow))] : null);
}

async function start(path, label, button) {
  // Not `disabled`: that would take keyboard focus away from the button.
  if (button.getAttribute("aria-disabled") === "true") return;
  button.setAttribute("aria-disabled", "true");
  try {
    await api(path, { method: "POST" });
    toast(`Started ${label}`);
  } catch (e) {
    toast(`Could not start ${label}: ${e.message}`);
    button.setAttribute("aria-disabled", "false");
  }
  refresh();
}
const runJob = (name, button) => start(`jobs/${encodeURIComponent(name)}/run`, name, button);
const checkRepo = (name, button) => start(`repositories/${encodeURIComponent(name)}/check`, `check of ${name}`, button);

function announceFinished(before, after) {
  const now = new Map(after.map((j) => [j.name, j]));
  for (const old of before) {
    const j = now.get(old.name);
    if (!old.running_since || !j || j.running_since) continue;
    toast({ success: `${j.name} finished`, warning: `${j.name} finished with warnings`, failed: `${j.name} failed` }[j.last?.status] || `${j.name} stopped`);
  }
}

// ---- activity ------------------------------------------------------------

let runLimit = 50;

async function loadRuns() {
  const query = new URLSearchParams({ limit: runLimit + 1 });
  if ($("f-job").value) query.set("job", $("f-job").value);
  if ($("f-status").value) query.set("status", $("f-status").value);
  const asked = query.toString();
  loadRuns.latest = asked;
  const runs = await api("history?" + asked);
  if (loadRuns.latest !== asked) return; // the filter changed meanwhile
  $("more").hidden = runs.length <= runLimit;
  const shown = runs.slice(0, runLimit);
  render($("runs"), asked + JSON.stringify(shown), () => {
    if (!shown.length) {
      const filtered = $("f-job").value || $("f-status").value;
      return h("div", { className: "panel" }, filtered ? empty("No matching runs", "Change the filters to see more.") : empty("No runs yet", "Runs appear here once a job has finished."));
    }
    const heads = [["Started"], ["Job"], ["Result"], ["Files", 1], ["Size", 1], ["Uploaded", 1], ["Duration", 1], ["Details"]];
    return h("div", { className: "panel scroll" }, h("table", { className: "runs" },
      h("thead", {}, h("tr", {}, heads.map(([t, num]) => h("th", { scope: "col", className: num ? "num" : "" }, t)))),
      h("tbody", {}, shown.map(runRow))));
  });
}

function runRow(r) {
  const notes = [...r.messages];
  if (r.copied.length) notes.push(`Copied ${r.copied.join(", ")}`);
  if (r.forgotten_snapshots) notes.push(`Removed ${plural(r.forgotten_snapshots, "old snapshot")}`);
  const num = (v) => h("td", { className: "num" }, v);
  return h("tr", {},
    h("td", { className: "nowrap" }, when(r.started)),
    h("td", {}, jobTitle(r.job)),
    h("td", {}, status(r.status)),
    num(number(r.stats?.files)), num(bytes(r.stats?.total_bytes)), num(bytes(r.stats?.stored_bytes)), num(duration(r)),
    h("td", { className: "msg" }, r.snapshot && h("div", {}, "Snapshot ", h("code", {}, r.snapshot.slice(0, 8))), notes.map((m) => h("div", {}, m))));
}

// ---- restore -------------------------------------------------------------

const restore = { repo: null, snaps: [], snap: null, path: "", query: "", picked: new Set(), target: "/tmp/restore", overwrite: true, dry: true };

const parentsPicked = (path) => [...restore.picked].some((p) => path.startsWith(p + "/"));

async function loadSnaps() {
  const repo = $("r-repo").value;
  restore.repo = repo;
  restore.snap = null;
  $("snaps").replaceChildren(h("div", { className: "empty" }, "Loading snapshots…"));
  showBrowserHint();
  if (!repo) {
    $("snaps").replaceChildren(empty("No repositories", "Add a [repositories.name] section to the config file."));
    return;
  }
  try {
    const snaps = await api(`repositories/${encodeURIComponent(repo)}/snapshots`);
    if (restore.repo !== repo) return;
    restore.snaps = snaps;
    const wanted = $("r-job").value;
    const names = [...new Set(snaps.map((s) => s.job))].sort();
    $("r-job").replaceChildren(h("option", { value: "" }, "All jobs"), ...names.map((n) => h("option", { value: n }, n)));
    $("r-job").value = names.includes(wanted) ? wanted : "";
    renderSnaps();
  } catch (e) {
    if (restore.repo !== repo) return;
    $("snaps").replaceChildren(h("div", { className: "empty" }, h("strong", {}, "Could not list snapshots"), h("p", {}, e.message),
      h("br"), h("button", { type: "button", onclick: loadSnaps }, "Try again")));
  }
}

function renderSnaps() {
  const job = $("r-job").value;
  const list = restore.snaps.filter((s) => !job || s.job === job);
  $("snaps").replaceChildren(...(list.length ? list.map((s) => h("button", {
    type: "button", className: "snap", "aria-pressed": String(restore.snap?.id === s.id), "data-id": s.id,
    onclick: () => openSnap(s) },
    h("b", {}, when(s.time)),
    h("span", {}, `${s.job} on ${s.hostname} · ${plural(s.stats.files, "file")} · ${bytes(s.stats.total_bytes)}`)))
    : [empty("No snapshots", "This repository has no restore points yet.")]));
}

function showBrowserHint() {
  $("browser").replaceChildren(empty("Choose a snapshot", "Then browse its files and pick what to restore."));
}

function openSnap(s) {
  restore.snap = s;
  restore.picked.clear();
  restore.query = "";
  for (const b of $("snaps").querySelectorAll(".snap")) b.setAttribute("aria-pressed", String(b.dataset.id === s.id));

  let timer;
  $("browser").replaceChildren(
    h("div", { className: "top" },
      h("div", { className: "crumbs", id: "crumbs" }),
      h("input", { type: "search", id: "search", placeholder: "Search this snapshot", "aria-label": "Search this snapshot",
        oninput: (e) => {
          clearTimeout(timer);
          timer = setTimeout(() => { restore.query = e.target.value.trim(); loadFiles(); }, 250);
        } })),
    h("div", { className: "files", id: "files" }),
    h("div", { className: "command", id: "command" }));
  // Start in the folder that was backed up instead of at the root of the disk.
  const source = s.paths.length === 1 ? s.paths[0].replaceAll("\\", "/").replace(/^\/+/, "") : "";
  restore.path = source;
  buildCommand();
  loadFiles();
  if (matchMedia("(max-width: 860px)").matches) $("browser").scrollIntoView();
}

function go(path) {
  restore.path = path;
  restore.query = "";
  $("search").value = "";
  loadFiles();
}

async function loadFiles() {
  const { repo, snap, path, query } = restore;
  const parts = path.split("/").filter(Boolean);
  $("crumbs").replaceChildren(...(query ? [h("span", {}, `Results for “${query}”`), h("button", { type: "button", className: "link", onclick: () => go(path) }, "Clear")]
    : [h("button", { type: "button", className: "link", onclick: () => go("") }, "All files"),
      ...parts.flatMap((p, i) => [h("span", {}, "/"), i === parts.length - 1 ? h("span", { "aria-current": "location" }, p)
        : h("button", { type: "button", className: "link", onclick: () => go(parts.slice(0, i + 1).join("/")) }, p)])]));
  const box = $("files");
  const loading = setTimeout(() => box.replaceChildren(h("div", { className: "empty" }, "Loading files…")), 200);
  const current = () => restore.snap === snap && restore.path === path && restore.query === query;
  try {
    const params = new URLSearchParams(query ? { q: query } : { path });
    const list = await api(`repositories/${encodeURIComponent(repo)}/snapshots/${snap.id}/files?${params}`);
    clearTimeout(loading);
    if (!current()) return;
    // The source was a single file: show the folder it is in.
    if (!list.total && !query && path && path === snap.paths[0]?.replace(/^\/+/, "") && !loadFiles.up) {
      loadFiles.up = true;
      go(parts.slice(0, -1).join("/"));
      return;
    }
    loadFiles.up = false;
    renderFiles(list, query);
  } catch (e) {
    clearTimeout(loading);
    if (current()) box.replaceChildren(empty("Could not read this snapshot", e.message));
  }
}

function renderFiles(list, query) {
  const box = $("files");
  box.scrollTop = 0;
  if (!list.total) {
    box.replaceChildren(query ? empty("Nothing found", "No file or folder name contains this text.") : empty("Empty folder", "This folder had no files in it."));
    return;
  }
  const row = (e) => {
    const inherited = parentsPicked(e.path);
    const name = query ? h("span", {}, e.name, h("small", {}, "/" + e.path)) : h("span", {}, e.name);
    const label = e.kind === "dir"
      ? h("button", { type: "button", className: "link", onclick: () => go(e.path) }, name) : name;
    return h("tr", {},
      h("td", { className: "pick" }, h("input", { type: "checkbox", "aria-label": `Restore ${e.name}`, checked: inherited || restore.picked.has(e.path), disabled: inherited,
        onchange: (ev) => {
          if (ev.target.checked) {
            for (const p of [...restore.picked]) if (p.startsWith(e.path + "/")) restore.picked.delete(p);
            restore.picked.add(e.path);
          } else restore.picked.delete(e.path);
          buildCommand();
        } })),
      h("td", {}, h("div", { className: "name" }, icon(e.kind), label)),
      h("td", { className: "num" }, e.kind === "symlink" ? "Link" : e.kind === "dir" && query ? "–" : bytes(e.size)),
      h("td", { className: "num when" }, e.mtime == null ? "–" : when(e.mtime * 1000)));
  };
  box.replaceChildren(h("table", {},
    h("thead", {}, h("tr", {}, h("th", { className: "pick", "aria-label": "Restore" }), h("th", { scope: "col" }, "Name"),
      h("th", { scope: "col", className: "num" }, "Size"), h("th", { scope: "col", className: "num when" }, "Modified"))),
    h("tbody", {}, list.entries.map(row))));
  if (list.total > list.entries.length) {
    box.append(h("p", { className: "empty" }, `Showing ${number(list.entries.length)} of ${number(list.total)}. Use search to narrow it down.`));
  }
}

const quote = (s) => (/^[\w@%+=:,./-]+$/.test(s) ? s : `'${s.replaceAll("'", `'\\''`)}'`);
/** Escape glob characters, so that a file called `a[1]*.txt` matches only itself. */
const literal = (path) => path.replace(/[\\*?[\]{}]/g, "\\$&");

function commandText() {
  const lines = [`cbr restore -r ${quote(restore.repo)} ${restore.snap.id.slice(0, 12)} --target ${quote(restore.target || "/tmp/restore")}`];
  for (const p of [...restore.picked].sort()) lines.push(`-i ${quote(literal(p))}`);
  if (!restore.overwrite) lines.push("--no-overwrite");
  if (restore.dry) lines.push("--dry-run");
  return lines.join(" \\\n  ");
}

function buildCommand() {
  const text = h("pre", { tabIndex: 0 }, commandText());
  const summary = h("h3", {});
  const update = () => {
    text.textContent = commandText();
    summary.textContent = restore.picked.size ? `Restore ${plural(restore.picked.size, "selected item")}` : "Restore the whole snapshot";
  };
  update();
  const check = (label, get, set) => h("label", {}, h("input", { type: "checkbox", checked: get(), onchange: (e) => { set(e.target.checked); update(); } }), label);
  $("command").replaceChildren(
    summary,
    h("div", { className: "row" },
      h("label", {}, "Restore into", h("input", { type: "text", value: restore.target, spellcheck: false, title: "Use / to restore to the original location",
        oninput: (e) => { restore.target = e.target.value.trim(); update(); } })),
      check("Replace changed files", () => restore.overwrite, (v) => { restore.overwrite = v; }),
      check("Preview only", () => restore.dry, (v) => { restore.dry = v; })),
    text,
    h("div", { className: "row" },
      h("button", { type: "button", className: "primary", onclick: () => copy(commandText(), text) }, "Copy command"),
      h("span", { className: "muted" }, "Run it in a terminal on the server.")));
}

async function copy(value, element) {
  try {
    await navigator.clipboard.writeText(value);
    toast("Command copied");
  } catch {
    // Browsers only allow clipboard access on https and localhost.
    getSelection().selectAllChildren(element);
    toast("Press Ctrl+C to copy the selected command");
  }
}

// ---- page ----------------------------------------------------------------

const VIEWS = ["jobs", "activity", "restore"];
let view = null;

function route() {
  const wanted = location.hash.slice(1);
  if (wanted === "main") return; // skip link
  const next = VIEWS.includes(wanted) ? wanted : "jobs";
  if (next === view) return;
  view = next;
  scrollTo(0, 0);
  for (const v of VIEWS) $("view-" + v).hidden = v !== view;
  for (const a of document.querySelectorAll("nav a")) {
    if (a.hash === "#" + view) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  }
  if (overview) enterView();
}

function enterView() {
  if (view === "activity") loadRuns().catch(showOffline);
  if (view === "restore") loadSnaps();
}

function fillSelect(select, names, first) {
  const key = JSON.stringify(names);
  if (select.dataset.key === key) return;
  select.dataset.key = key;
  const value = select.value;
  select.replaceChildren(...(first ? [h("option", { value: "" }, first)] : []), ...names.map((n) => h("option", { value: n }, jobTitle(n))));
  if (names.includes(value)) select.value = value;
}

function showOffline(e) {
  $("live").className = "live off";
  $("live").textContent = "Offline";
  $("offline").hidden = false;
  $("offline").textContent = `Not up to date: ${e.message}. Trying again…`;
}

let timer = null;
let refreshing = false;
async function refresh() {
  if (refreshing) return;
  refreshing = true;
  clearTimeout(timer);
  let delay = 5000;
  try {
    const first = !overview;
    const data = await api("overview");
    if (overview) {
      announceFinished(overview.jobs, data.jobs);
      const checks = (d) => d.repositories.map((r) => ({ name: `Check of ${r.name}`, running_since: r.checking_since, last: r.last_check }));
      announceFinished(checks(overview), checks(data));
    }
    overview = data;
    $("host").textContent = `${data.hostname} · v${data.version}`;
    $("live").className = "live on";
    $("live").textContent = "Live";
    $("offline").hidden = true;
    const bad = data.jobs.filter((j) => stateOf(j) === "failed").length;
    document.title = (bad ? `(${bad} failed) ` : "") + "Backup and Recovery";
    fillSelect($("f-job"), [...data.jobs.map((j) => j.name), ...data.repositories.map((r) => CHECK + r.name)], "All jobs");
    fillSelect($("r-repo"), data.repositories.map((r) => r.name));
    renderHealth(data.jobs, data.repositories);
    renderJobs(data.jobs);
    renderRepos(data.repositories);
    if (first) enterView();
    else if (view === "activity") await loadRuns();
    if (data.jobs.some((j) => j.running_since) || data.repositories.some((r) => r.checking_since)) delay = 1500;
  } catch (e) {
    showOffline(e);
  } finally {
    refreshing = false;
    if (!document.hidden) timer = setTimeout(refresh, delay);
  }
}

function setTheme(choice) {
  const system = matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
  const theme = choice || system;
  document.documentElement.dataset.theme = theme;
  $("theme").textContent = theme === "dark" ? "Light theme" : "Dark theme";
}

setTheme(localStorage.getItem("cbr-theme"));
matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => setTheme(localStorage.getItem("cbr-theme")));
$("theme").addEventListener("click", () => {
  const next = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  localStorage.setItem("cbr-theme", next);
  setTheme(next);
});
$("signout").addEventListener("click", () => {
  localStorage.removeItem(TOKEN);
  location.reload();
});
for (const id of ["f-job", "f-status"]) {
  $(id).addEventListener("change", () => { runLimit = 50; loadRuns().catch(showOffline); });
}
$("more").addEventListener("click", () => { runLimit = Math.min(runLimit + 100, 999); loadRuns().catch(showOffline); });
$("r-repo").addEventListener("change", loadSnaps);
$("r-job").addEventListener("change", renderSnaps);

document.addEventListener("mouseover", (e) => {
  const el = e.target.closest?.("[data-tip]");
  const tip = $("tip");
  tip.hidden = !el;
  if (!el) return;
  tip.textContent = el.dataset.tip;
  const r = el.getBoundingClientRect();
  tip.style.left = Math.max(8, Math.min(r.left + r.width / 2 - tip.offsetWidth / 2, innerWidth - tip.offsetWidth - 8)) + "px";
  tip.style.top = (r.top > tip.offsetHeight + 16 ? r.top - tip.offsetHeight - 8 : r.bottom + 8) + "px";
});
document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });
addEventListener("hashchange", route);

route();
refresh();

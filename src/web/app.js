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
const PHASES = { "pre-command": "Running pre-command", backup: "Backing up", retention: "Removing old snapshots", replicate: "Updating standby copies",
  check: "Verifying the repository", drill: "Testing a restore", restore: "Restoring", copy: "Copying to other repositories", "post-command": "Running post-command" };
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
// 24 hours everywhere, like the schedules in the config.
const CLOCK = { hour: "2-digit", minute: "2-digit", hourCycle: "h23" };
const clock = (t) => new Date(t).toLocaleTimeString(undefined, CLOCK);
function when(t) {
  const d = new Date(t);
  const year = d.getFullYear() === new Date().getFullYear() ? undefined : "numeric";
  return d.toLocaleString(undefined, { year, month: "short", day: "numeric", ...CLOCK });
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

/** Shorten a long path in the middle: `/srv/…/customers/data`. */
function shortPath(path) {
  if (path.length <= 44) return path;
  const parts = path.split("/");
  let tail = parts.pop();
  while (parts.length > 2 && tail.length + parts.at(-1).length < 32) tail = parts.pop() + "/" + tail;
  return parts.length > 2 ? `${parts.slice(0, 2).join("/")}/…/${tail}` : path;
}

const DAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const SHORT_DAYS = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
/** Say common cron expressions in words; anything unusual is shown as it is. */
function describeSchedule(expr) {
  if (!expr) return "Only when started by hand";
  const named = { "@hourly": "Every hour", "@daily": "Every day at 00:00", "@weekly": "Every Sunday at 00:00",
    "@monthly": "On day 1 of every month at 00:00", "@yearly": "Every year on January 1 at 00:00" }[expr.trim()];
  if (named) return named;
  const f = expr.trim().split(/\s+/);
  if (f.length !== 5) return expr;
  const [min, hour, dom, month, dow] = f;
  const isNumber = (v) => /^\d+$/.test(v);
  if (month !== "*" || !isNumber(min)) {
    const every = /^\*\/(\d+)$/.exec(min);
    return every && 60 % every[1] === 0 && [hour, dom, month, dow].every((v) => v === "*") ? `Every ${every[1]} minutes` : expr;
  }
  const mm = min.padStart(2, "0");
  if (dom === "*" && dow === "*") {
    if (hour === "*") return `Every hour at :${mm}`;
    const step = /^\*\/(\d+)$/.exec(hour);
    if (step && 24 % step[1] === 0) return `Every ${step[1]} hours at :${mm}`;
  }
  if (!hour.split(",").every(isNumber)) return expr;
  const at = "at " + hour.split(",").map((v) => `${v.padStart(2, "0")}:${mm}`).join(" and ");
  if (dom === "*" && dow === "*") return `Every day ${at}`;
  if (dom === "*") {
    const day = (v) => (/^[0-7]$/.test(v) ? v % 7 : SHORT_DAYS.indexOf(v.toUpperCase()));
    if (dow.includes("-")) {
      const [from, to] = dow.split("-").map(day);
      if (from === 1 && to === 5) return `Weekdays ${at}`;
      return from >= 0 && to >= 0 ? `${DAYS[from]} to ${DAYS[to]} ${at}` : expr;
    }
    const days = dow.split(",").map(day);
    return days.every((d) => d >= 0) ? `Every ${days.map((d) => DAYS[d]).join(" and ")} ${at}` : expr;
  }
  return dow === "*" && isNumber(dom) ? `On day ${dom} of every month ${at}` : expr;
}

const BACKENDS = { fs: "Local disk", local: "Local disk", s3: "S3 storage", minio: "MinIO", wasabi: "Wasabi", r2: "Cloudflare R2",
  azblob: "Azure Blob Storage", gcs: "Google Cloud Storage", b2: "Backblaze B2", sftp: "SFTP server", webdav: "WebDAV", ftp: "FTP server",
  gdrive: "Google Drive", dropbox: "Dropbox", onedrive: "OneDrive" };

function toast(msg) {
  $("toast").textContent = msg;
  $("toast").classList.add("show");
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => $("toast").classList.remove("show"), 4000);
}

/** Replace the children of `box` only when `key` changed; keeps keyboard focus and scrolling. */
let tipOwner = null;
function render(box, key, build) {
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  const focused = box.contains(document.activeElement) ? document.activeElement.dataset.focus : null;
  box.replaceChildren(...[build()].flat().filter(Boolean));
  if (focused) box.querySelector(`[data-focus="${CSS.escape(focused)}"]`)?.focus({ preventScroll: true });
  if (tipOwner && !tipOwner.isConnected) showTip(null);
}
const empty = (title, text) => h("div", { className: "empty" }, h("strong", {}, title), text);

// ---- server --------------------------------------------------------------

const TOKEN = "cbr-token";
let signingIn = null;

function signIn(message, options) {
  signingIn ??= askSignIn(message, options).finally(() => { signingIn = null; });
  return signingIn;
}

async function api(path, options = {}) {
  for (;;) {
    const token = localStorage.getItem(TOKEN);
    const headers = { "X-CBR": "1" };
    if (token) headers.Authorization = "Bearer " + token;
    if (options.body) headers["Content-Type"] = "application/json";
    let res;
    try {
      res = await fetch("api/" + path, { ...options, headers });
    } catch {
      throw new Error("the cbr daemon is not reachable");
    }
    if (res.status === 401) {
      // Another request may have signed in with a new token meanwhile.
      if (localStorage.getItem(TOKEN) === token) await signIn(token ? "Please sign in again." : "");
      continue;
    }
    $("signout").hidden = !token;
    const body = await res.json().catch(() => ({}));
    if (body?.needs_two_step) forceTwoStep();
    if (!res.ok) throw new Error(body?.error || `the server answered ${res.status}`);
    return body;
  }
}

// ---- jobs ----------------------------------------------------------------

let overview = null;
const stateOf = (j) => (j.running_since ? "running" : j.last ? j.last.status : "never");

const CHECK = "check:";
const DRILL = "drill:";
const RESTORE = "restore:";
const jobTitle = (name) => (name.startsWith(CHECK) ? `Check of ${name.slice(CHECK.length)}`
  : name.startsWith(DRILL) ? `Restore drill of ${name.slice(DRILL.length)}`
    : name.startsWith(RESTORE) ? `Restore of ${name.slice(RESTORE.length)}` : name);

function healthOf(jobs, repos) {
  const damaged = repos.filter((r) => r.last_check?.status === "failed");
  if (damaged.length) return ["failed", damaged.length === 1 ? `Repository ${damaged[0].name} needs attention` : `${damaged.length} repositories need attention`, "Its last check failed. Details are listed with the repository."];
  const failed = jobs.filter((j) => stateOf(j) === "failed").length;
  const late = jobs.filter((j) => j.late && stateOf(j) !== "failed").length;
  const warned = jobs.filter((j) => stateOf(j) === "warning" || (j.missed && stateOf(j) !== "failed")).length;
  const running = jobs.filter((j) => j.running_since).length;
  const never = jobs.filter((j) => stateOf(j) === "never").length;
  if (failed) return ["failed", `${plural(failed, "backup job")} failed`, "See the message below, fix the cause and run the job again."];
  if (late) return ["failed", `${plural(late, "job has", "jobs have")} no recent backup`, "Run a backup now, and find out what went wrong."];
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

function jobRow(j, missedShown) {
  const state = stateOf(j);
  const fact = (label, value, title, tag) => h("div", { className: "fact", title: title || "" }, h("span", {}, label), h("b", {}, value), tag && h("small", {}, tag));
  const target = [j.repository, ...j.copy_to].join(" → ");
  return h("article", { className: "job" },
    h("div", { className: "who" },
      h("h3", {}, h("a", { href: "#job/" + encodeURIComponent(j.name), "data-focus": "open-" + j.name }, j.name)),
      h("div", { className: "sub", title: `${j.sources.join(", ")} to ${target}` }, `${j.sources.slice(0, 2).map(shortPath).join(", ")}${j.sources.length > 2 ? ` and ${j.sources.length - 2} more` : ""} to ${target}`)),
    h("div", { className: "state" }, status(state), strip(j)),
    fact("Last backup", j.last_backup ? relative(j.last_backup.finished) : "None yet", j.last_backup && when(j.last_backup.finished)),
    fact("Next run", j.next_run ? relative(j.next_run) : j.schedule ? "Never" : "Manual only", j.next_run && `${when(j.next_run)}. ${describeSchedule(j.schedule)}`,
      j.missed && missedShown && "Missed the last one"),
    fact("Size", bytes(j.last_backup?.stats?.total_bytes)),
    h("div", { className: "act" },
      overview.operate && h("button", { type: "button", "aria-disabled": String(!!j.running_since), "data-focus": "run-" + j.name, "aria-label": `Run ${j.name} now`,
        onclick: (e) => runJob(j.name, e.currentTarget) }, j.running_since ? "Running" : "Run now")),
    notices(j, missedShown));
}

/** What needs to be said about a job right now: progress, errors, missed runs. */
function notices(j, missedShown = false) {
  const state = stateOf(j);
  return [
    j.running_since ? runningBox(j)
      : j.last?.messages.length && state !== "success" ? h("div", { className: "extra " + state }, j.last.messages.join("\n")) : null,
    j.late && h("div", { className: "extra failed" }, `The newest backup is older than ${plural(j.settings.max_age_hours, "hour")}, the most that this job allows.`),
    j.missed && !missedShown && h("div", { className: "extra warning" },
      "A scheduled run was missed, probably because cbr or this computer was off. Run it now, or set catch_up = true for this job."),
  ];
}

/** 0 failed, 1 needs a look, 2 fine. Uses the last result, so a job does not move when it is started. */
const rank = (j) => (j.last?.status === "failed" || j.late ? 0 : j.last?.status === "warning" || j.missed ? 1 : 2);
/** Jobs with problems first, otherwise by name. */
const byUrgency = (jobs) => [...jobs].sort((a, b) => rank(a) - rank(b));

async function runAll(names, button) {
  if (button.getAttribute("aria-disabled") === "true") return;
  button.setAttribute("aria-disabled", "true");
  const results = await Promise.allSettled(names.map((n) => api(`jobs/${encodeURIComponent(n)}/run`, { method: "POST" })));
  const failed = names.filter((_, i) => results[i].status === "rejected");
  toast(failed.length ? `Could not start ${failed.join(", ")}` : `Started ${plural(names.length, "job")}`);
  if (failed.length) button.setAttribute("aria-disabled", "false");
  refresh();
}

/** Column names, once for the whole list. Narrow screens show them in every row instead. */
const heads = (...names) => h("div", { className: "job heads", "aria-hidden": "true" }, names.map((n) => h("span", {}, n)));

const SAMPLE = `[jobs.documents]
repository = "nas"
sources = ["/home/me/Documents"]
schedule = "0 2 * * *"`;

function renderJobs(all) {
  const box = $("job-list");
  $("job-search").hidden = all.length < 7;
  const query = $("job-search").value.trim().toLowerCase();
  const jobs = byUrgency(all).filter((j) => !query || [j.name, j.repository, ...j.sources, ...j.settings.tags].some((t) => t.toLowerCase().includes(query)));
  // Relative times change by the minute, a running job all the time.
  const tick = jobs.some((j) => j.running_since) ? Date.now() : Math.floor(Date.now() / 30000);
  // After downtime most jobs have missed a run: say it once instead of on every row.
  const missed = jobs.filter((j) => j.missed).map((j) => j.name);
  const together = missed.length > 1;
  const waiting = jobs.filter((j) => j.missed && !j.running_since).map((j) => j.name);
  const urgent = jobs.filter((j) => rank(j) < 2);
  const fine = jobs.filter((j) => rank(j) === 2);
  const group = (title, list, state) => list.length ? [h("h3", { className: "group-row " + state }, title, h("span", {}, number(list.length))), ...list.map((j) => jobRow(j, together))] : [];
  render(box, tick + query + JSON.stringify(jobs), () => jobs.length
    ? [heads("Job", "Last runs", "Last backup", "Next run", "Size", ""),
      together && h("div", { className: "missed extra warning" },
        h("p", {}, h("b", {}, `${missed.length} jobs missed a scheduled run.`), ` cbr or this computer was probably off. Set catch_up = true to make up for this by itself.`),
        overview.operate && waiting.length > 0 && h("button", { type: "button", "data-focus": "run-missed", onclick: (e) => runAll(waiting, e.currentTarget) }, `Run ${waiting.length === 1 ? "it" : `all ${waiting.length}`} now`)),
      // One kind of job needs no headings.
      ...(urgent.length && fine.length ? [...group("Needs attention", urgent, "warning"), ...group("No problems", fine, "")] : jobs.map((j) => jobRow(j, together)))]
    : all.length ? empty("No matching jobs", "No job name, folder, repository or tag contains this text.")
      : overview.manage ? h("div", { className: "empty" }, h("strong", {}, "Nothing is backed up yet"), "Choose where the backups go, then what to back up.", h("p", {}, h("a", { className: "button primary", href: "#setup" }, "Set up the first backup")))
      : h("div", { className: "empty" }, h("strong", {}, "No jobs yet"), "Add one to the config file, then restart the daemon:", h("br"), h("pre", { className: "sample" }, SAMPLE)));
}

const checkState = (r) => (r.checking_since ? "running" : r.last_check ? r.last_check.status : "never");

function repoRow(r) {
  const state = checkState(r);
  const [summary] = r.last_check?.messages || [];
  const fact = (label, value, title) => h("div", { className: "fact", title: title || "" }, h("span", {}, label), h("b", {}, value));
  const label = { success: "Verified", warning: "Incomplete", failed: "Check failed", running: "Checking", never: "Not checked" }[state];
  return h("article", { className: "job repo" },
    h("div", { className: "who" }, h("h3", {}, r.name), h("div", { className: "sub" }, BACKENDS[r.backend] || r.backend)),
    h("div", { className: "state" }, h("span", { className: "status " + state }, icon(state), label)),
    fact("Last check", r.last_check ? relative(r.last_check.finished) : "None yet", r.last_check && when(r.last_check.finished)),
    fact("Next check", r.next_check ? relative(r.next_check) : "Manual only", r.next_check && when(r.next_check)),
    h("div", { className: "act" }, overview.operate && h("button", { type: "button", "aria-disabled": String(!!r.checking_since), "data-focus": "check-" + r.name,
      "aria-label": `Check ${r.name} now`, onclick: (e) => checkRepo(r.name, e.currentTarget) }, r.checking_since ? "Checking" : "Check now")),
    summary && ["failed", "warning"].includes(state) && h("div", { className: "extra " + state }, summary));
}

function renderRepos(repos) {
  render($("repos"), Math.floor(Date.now() / 30000) + JSON.stringify(repos), () => repos.length
    ? [h("h2", {}, "Repositories"), h("div", { className: "jobs" }, heads("Repository", "State", "Last check", "Next check", ""), repos.map(repoRow))] : null);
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

const drillJob = (name, button) => start(`jobs/${encodeURIComponent(name)}/drill`, `restore drill of ${name}`, button);

function announceFinished(before, after) {
  const now = new Map(after.map((j) => [j.name, j]));
  for (const old of before) {
    const j = now.get(old.name);
    if (!old.running_since || !j || j.running_since) continue;
    toast({ success: `${j.name} finished`, warning: `${j.name} finished with warnings`, failed: `${j.name} failed` }[j.last?.status] || `${j.name} stopped`);
  }
}

// ---- emergency -----------------------------------------------------------

const LEVELS = { ok: "success", advice: "warning", problem: "failed" };

/** On the jobs page: one line, only when recovery is in doubt. */
function renderReadyNote(findings, jobs) {
  const open = findings.filter((f) => f.level !== "ok");
  const worst = open.some((f) => f.level === "problem") ? "failed" : "warning";
  render($("ready-note"), JSON.stringify([worst, open.length, jobs.length]), () => jobs.length && open.length
    ? h("a", { className: "ready-note " + worst, href: "#emergency" }, icon(worst),
      h("span", {}, worst === "failed" ? "Not ready for an emergency" : "Could be better prepared for an emergency"),
      h("b", {}, `See ${plural(open.length, "thing")} to improve`)) : null);
}

/** `code` in the texts of the server becomes a code element. */
const withCode = (text) => text.split("`").map((part, i) => (i % 2 ? h("code", {}, part) : part));

function renderEmergency(data) {
  const findings = data.readiness;
  const problems = findings.filter((f) => f.level === "problem").length;
  const advice = findings.filter((f) => f.level === "advice").length;
  const [state, title, text] = problems ? ["failed", "Not ready for an emergency", "Fix the red items first: with these, data would be lost."]
    : advice ? ["warning", "Almost ready for an emergency", "Recovery should work, but some of it is unproven."]
      : ["success", "Ready for an emergency", "Backups are recent, kept away from here and proven to restore."];
  render($("ready-head"), state + problems + advice, () => h("div", { className: "say " + state }, icon(state), h("div", {}, h("h2", {}, title), h("p", {}, text))));
  const order = { problem: 0, advice: 1, ok: 2 };
  render($("ready-list"), JSON.stringify(findings), () => [...findings].sort((a, b) => order[a.level] - order[b.level]).map((f) =>
    h("article", { className: "finding " + LEVELS[f.level] }, icon(LEVELS[f.level]),
      h("div", {}, h("h3", {}, f.title),
        f.details.length > 0 && h("ul", {}, f.details.map((d) => h("li", {}, d))),
        f.fix && h("p", {}, withCode(f.fix))))));
  render($("drills"), Math.floor(Date.now() / 30000) + JSON.stringify(data.jobs.map((j) => [j.name, j.drill])), () => data.jobs.length
    ? [h("h2", { className: "group" }, "Restore drills"),
      h("p", { className: "about" }, "A drill restores the newest backup into a scratch folder, checks every file and database dump, and deletes it again. Your own files are not touched."),
      h("div", { className: "jobs" }, heads("Job", "Result", "Last drill", "Time needed", ""), data.jobs.map(drillRow))] : null);
  render($("lost"), String(data.windows), () => [h("h2", { className: "group" }, "If this computer is lost"),
    h("p", { className: "about" }, "This page is gone then too. A recovery kit has the settings, keys, this program and the steps for a new computer. Make it here, then keep it somewhere else:"),
    h("div", { className: "kit" }, h("code", {}, "cbr recovery-kit"), h("button", { type: "button", onclick: (e) => copy("cbr recovery-kit", e.currentTarget.previousSibling) }, "Copy"))]);
}

function drillRow(j) {
  const { last, running_since, next } = j.drill;
  const state = running_since ? "running" : last ? last.status : "never";
  const label = { success: "Restorable", warning: "Restorable, with warnings", failed: "Drill failed", running: "Restoring", never: "Never tested" }[state];
  const fact = (name, value, title) => h("div", { className: "fact", title: title || "" }, h("span", {}, name), h("b", {}, value));
  return h("article", { className: "job repo" },
    h("div", { className: "who" }, h("h3", {}, h("a", { href: "#job/" + encodeURIComponent(j.name) }, j.name)), h("div", { className: "sub" }, j.last_backup?.stats ? `${bytes(j.last_backup.stats.total_bytes)} to restore` : "No backup yet")),
    h("div", { className: "state" }, h("span", { className: "status " + state }, icon(state), label)),
    fact("Last drill", last ? relative(last.finished) : "None yet", last && when(last.finished)),
    fact("Time needed", last && last.status !== "failed" ? duration(last) : "–"),
    h("div", { className: "act" }, overview.operate && h("button", { type: "button", "aria-disabled": String(!!running_since), "data-focus": "drill-" + j.name, "aria-label": `Test a restore of ${j.name}`,
      title: next ? `Next drill ${relative(next)}` : "Not scheduled", onclick: (e) => drillJob(j.name, e.currentTarget) }, running_since ? "Testing" : "Test restore")),
    last?.messages.length > 0 && !running_since && h("div", { className: "extra " + (state === "success" ? "plain" : state) }, last.messages.join("\n")));
}

// ---- one job -------------------------------------------------------------

let jobName = null;

/** Round up to 1, 2 or 5 times a power of the unit's base, for a clean axis. */
function niceMax(v, base) {
  let unit = 1;
  while (v / unit >= base) unit *= base;
  const x = v / unit;
  const step = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000].find((n) => n >= x);
  return (step && step < base ? step : base) * unit;
}

/** Column chart of one value per run. Runs without a value (failed) get a cross. */
function columns(title, runs, value, format, base) {
  const values = runs.map(value);
  const max = niceMax(Math.max(...values.map((v) => v ?? 0), 1), base);
  const known = values.filter((v) => v != null);
  const average = known.length ? known.reduce((a, b) => a + b, 0) / known.length : 0;
  const describe = (r, v) => `${v == null ? LABELS[r.status] : format(v)}\n${when(r.started)}${v == null || r.status === "success" ? "" : " · " + LABELS[r.status]}`;
  const slots = runs.map((r, i) => {
    const text = describe(r, values[i]);
    const mark = values[i] == null ? h("b", {}, "×") : h("i");
    if (values[i] != null) mark.style.height = (values[i] / max) * 100 + "%";
    // One tab stop per chart; arrow keys move between the columns.
    return h("div", { className: "slot", role: "img", "data-tip": text, "aria-label": text.replace("\n", ", "), tabIndex: i === runs.length - 1 ? 0 : -1 }, mark);
  });
  const line = (share) => {
    const el = h("div", { className: "grid" }, h("span", {}, format(max * share)));
    el.style.bottom = share * 100 + "%";
    return el;
  };
  return h("div", { className: "panel chart" },
    h("h3", {}, title), h("p", {}, `${format(average)} on average`),
    h("div", { className: "plot", role: "group", "aria-label": title, onkeydown: (e) => {
      const next = slots[slots.indexOf(document.activeElement) + ({ ArrowLeft: -1, ArrowRight: 1 }[e.key] || NaN)];
      if (!next) return;
      e.preventDefault();
      document.activeElement.tabIndex = -1;
      next.tabIndex = 0;
      next.focus();
    } }, line(1), line(0.5), slots),
    h("div", { className: "axis" }, h("span", {}, when(runs[0].started)), h("span", {}, when(runs.at(-1).started))));
}

function retentionText(p) {
  if (!p) return "Every snapshot is kept";
  const parts = [["keep_last", "latest"], ["keep_hourly", "hourly"], ["keep_daily", "daily"], ["keep_weekly", "weekly"], ["keep_monthly", "monthly"], ["keep_yearly", "yearly"]]
    .filter(([k]) => p[k]).map(([k, label]) => `${p[k]} ${label}`);
  return "Keeps " + (parts.length > 1 ? parts.slice(0, -1).join(", ") + " and " + parts.at(-1) : parts[0]);
}

function settingsList(j) {
  const s = j.settings;
  const codes = (list) => list.map((v) => h("code", {}, v));
  const rows = [
    ["Backs up", codes(j.sources)],
    ["Stored in", [j.repository]],
    j.copy_to.length && ["Copied to", [j.copy_to.join(", ")]],
    ["Schedule", [describeSchedule(j.schedule), describeSchedule(j.schedule) !== j.schedule && j.schedule ? h("code", { className: "muted" }, j.schedule) : null]],
    ["Retention", [retentionText(s.retention), s.retention ? (s.prune ? ", and frees the space of removed snapshots" : ". Space is freed by the next prune") : ""]],
    s.exclude.length && ["Leaves out", codes(s.exclude)],
    s.tags.length && ["Tags", [s.tags.join(", ")]],
    (s.pre_command || s.post_command) && ["Commands", [[s.pre_command && "One before", s.post_command && (s.pre_command ? "one after" : "One after")].filter(Boolean).join(" and ") + " the backup"]],
    ["If a run is missed", [s.catch_up ? "It runs when cbr starts again" : "It waits for the next scheduled time"]],
    s.retries > 0 && ["If a run fails", [`cbr tries again ${s.retries === 1 ? "once" : `up to ${s.retries} times`}, after ${plural(s.retry_wait_minutes, "minute")}`]],
    s.max_age_hours > 0 && ["Oldest allowed backup", [plural(s.max_age_hours, "hour")]],
    ["Restore drills", [j.drill.next ? `Next ${relative(j.drill.next)}` : "Not scheduled"]],
    s.boot_test && ["Boot test", ["Starts virtual machines from the backup in each restore drill"]],
    s.replicas.length && ["Standby copies", [s.replicas.join(", ")]],
    s.local_only && ["File systems", ["All disks of this computer, no network shares"]],
    s.one_file_system && ["File systems", ["Stays on the file system of each folder"]],
  ].filter(Boolean);
  return h("dl", { className: "panel settings" }, rows.map(([k, v]) => h("div", {}, h("dt", {}, k), h("dd", {}, v.filter(Boolean)))));
}

function renderJobHead(j) {
  const tick = j.running_since ? Date.now() : Math.floor(Date.now() / 30000);
  render($("job-head"), tick + JSON.stringify(j), () => {
    const st = j.last_backup?.stats;
    const figures = [
      ["Last backup", j.last_backup ? relative(j.last_backup.finished) : "None yet"],
      ["Next run", j.next_run ? relative(j.next_run) : "Manual only"],
      ["Size", bytes(st?.total_bytes)],
      ["Files", number(st?.files)],
      ["Restore tested", j.drill.running_since ? "Testing now" : !j.drill.last ? "Never" : (j.drill.last.status === "failed" ? "Failed " : "") + relative(j.drill.last.finished)],
    ];
    return [
      h("div", { className: "job-head" },
        h("div", {}, h("h2", { id: "job-title" }, j.name), status(stateOf(j))),
        h("div", { className: "buttons" },
          overview.manage && h("a", { className: "button", "data-focus": "change", href: "#setup/job/" + encodeURIComponent(j.name) }, "Change"),
          h("button", { type: "button", "data-focus": "snaps", onclick: () => openRestore(j) }, "Restore files"),
          overview.operate && h("button", { type: "button", "data-focus": "drill", "aria-disabled": String(!!j.drill.running_since), title: "Restores the newest backup to a scratch folder, checks it and deletes it again",
            onclick: (e) => drillJob(j.name, e.currentTarget) }, j.drill.running_since ? "Testing" : "Test restore"),
          overview.operate && h("button", { type: "button", className: "primary", "data-focus": "run", "aria-disabled": String(!!j.running_since),
            onclick: (e) => runJob(j.name, e.currentTarget) }, j.running_since ? "Running" : "Run now"))),
      ...notices(j),
      h("dl", { className: "figures" }, figures.map(([k, v]) => h("div", {}, h("dt", {}, k), h("dd", {}, v)))),
    ];
  });
}

let screensOf = null;
/** What the machines showed on their screens in the last boot test. */
async function loadScreens(j) {
  const box = $("job-screens");
  const key = j.name + (j.drill.last?.finished || "");
  if (!overview.restoring || !j.settings.boot_test) {
    screensOf = null;
    return render(box, "none", () => null);
  }
  if (screensOf === key) return;
  screensOf = key;
  const at = `jobs/${encodeURIComponent(j.name)}/pictures`;
  const list = await api(at).catch(() => []);
  const all = await Promise.all(list.map(async (p) => {
    const res = await fetch(`api/${at}/${encodeURIComponent(p.file)}`, { headers: { "X-CBR": "1", Authorization: "Bearer " + localStorage.getItem(TOKEN) } });
    if (!res.ok) return null;
    const src = await new Promise(async (done) => { const r = new FileReader(); r.onload = () => done(r.result); r.readAsDataURL(await res.blob()); });
    const name = decodeURIComponent(p.file);
    return h("figure", {}, h("img", { src, alt: `Screen of ${name} in the boot test` }), h("figcaption", {}, h("b", {}, name), ` ${relative(p.time)}`));
  }));
  if (jobName !== j.name) return;
  render(box, key + list.length, () => all.some(Boolean) ? [h("h3", {}, "Screens in the last boot test"), h("div", { className: "screens" }, all.filter(Boolean))] : null);
}

async function loadJob() {
  const name = jobName;
  const j = overview.jobs.find((x) => x.name === name);
  if (!j) {
    screensOf = null;
    for (const id of ["job-charts", "job-screens", "job-runs", "job-settings"]) render($(id), "none", () => null);
    return render($("job-head"), "gone" + name, () => h("h2", { id: "job-title" }, `There is no job called ${name}`));
  }
  renderJobHead(j);
  render($("job-settings"), JSON.stringify([name, j.sources, j.schedule, j.copy_to, j.settings, j.drill.next && relative(j.drill.next)]), () => settingsList(j));
  loadScreens(j);
  const runs = await api("history?" + new URLSearchParams({ job: name, limit: 30 }));
  if (jobName !== name || view !== "job") return;
  const key = name + JSON.stringify(runs);
  render($("job-charts"), key, () => {
    if (runs.length < 2) return null; // nothing to compare yet
    const oldestFirst = [...runs].reverse();
    return h("div", { className: "charts" },
      columns("New data uploaded per run", oldestFirst, (r) => r.stats?.stored_bytes, bytes, 1024),
      columns("Duration per run", oldestFirst, (r) => (r.stats ? (new Date(r.finished) - new Date(r.started)) / 1000 : null), axisSeconds, 60));
  });
  render($("job-runs"), key, () => runs.length ? runsTable(runs.slice(0, 10), false)
    : h("div", { className: "panel" }, empty("No runs yet", "Run the job now, or wait for its schedule.")));
}
const axisSeconds = (s) => (s === 0 ? "0" : s < 60 ? `${+s.toFixed(1)} s` : s < 3600 ? `${+(s / 60).toFixed(1)} min` : `${+(s / 3600).toFixed(1)} h`);

/** Open the restore view with this job's snapshots. */
function openRestore(j) {
  $("r-repo").value = j.repository;
  $("r-job").replaceChildren(h("option", { value: j.name }, j.name)); // loadSnaps keeps it selected
  location.hash = "#restore";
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
    return runsTable(shown, true);
  });
}

/** `full` adds the job name and sizes, and groups the runs by day. */
function runsTable(runs, full) {
  let day = null;
  const rows = runs.flatMap((r) => {
    const heading = full && dayName(r.started) !== day && (day = dayName(r.started));
    return [heading && h("tr", { className: "day-row" }, h("th", { colSpan: 8, scope: "colgroup" }, heading)), runRow(r, full)].filter(Boolean);
  });
  const heads = [["Started"], full && ["Job"], ["Result"], full && ["Files", 1], full && ["Size", 1], ["Uploaded", 1], ["Duration", 1], ["Details"]].filter(Boolean);
  return h("div", { className: "panel scroll" }, h("table", { className: "runs" },
    h("thead", {}, h("tr", {}, heads.map(([t, num]) => h("th", { scope: "col", className: num ? "num" : "" }, t)))),
    h("tbody", {}, rows)));
}

function runRow(r, full) {
  // Routine facts share one line; messages get their own.
  const saved = r.snapshot && !r.job.startsWith(DRILL);
  const routine = [
    saved && h("a", { href: `#restore/${encodeURIComponent(r.repository)}/${r.snapshot}`, title: "Browse and restore its files" }, "Snapshot ", r.snapshot.slice(0, 8)),
    r.copied.length > 0 && `copied to ${[...new Set(r.copied.map((c) => c.split(":")[0]))].join(", ")}`,
    r.forgotten_snapshots > 0 && `${number(r.forgotten_snapshots)} old removed`,
  ].filter(Boolean).flatMap((part, i) => (i ? [" · ", part] : [part]));
  const num = (v) => h("td", { className: "num" }, v);
  return h("tr", {},
    h("td", { className: "nowrap time", title: when(r.started) }, full ? clock(r.started) : when(r.started)),
    full && h("td", { className: "job-name" }, r.job.startsWith(CHECK) || r.job.startsWith(DRILL) ? jobTitle(r.job) : h("a", { href: "#job/" + encodeURIComponent(r.job) }, r.job)),
    h("td", {}, status(r.status)),
    full && num(number(r.stats?.files)), full && num(bytes(r.stats?.total_bytes)), num(bytes(r.stats?.stored_bytes)), num(duration(r)),
    h("td", { className: "msg" }, r.messages.map((m) => h("div", { className: r.status === "success" ? "" : "said" }, m)), routine.length > 0 && h("div", {}, routine)));
}

// ---- restore -------------------------------------------------------------

const restore = { repo: null, snaps: [], snap: null, path: "", query: "", picked: new Set(), target: null, original: false, overwrite: true, dry: true, wanted: null, jobChosen: false };

const parentsPicked = (path) => [...restore.picked].some((p) => path.startsWith(p + "/"));

async function loadSnaps() {
  if (restore.link && overview.repositories.some((r) => r.name === restore.link)) $("r-repo").value = restore.link;
  restore.link = null;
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
    const linked = restore.wanted && snaps.find((s) => s.id === restore.wanted);
    const missing = restore.wanted && !linked;
    restore.wanted = null;
    const wanted = linked ? linked.job : $("r-job").value;
    const names = [...new Set(snaps.map((s) => s.job))].sort();
    $("r-job").replaceChildren(h("option", { value: "" }, "All jobs"), ...names.map((n) => h("option", { value: n }, n)));
    // One job at a time is what people look for; "All jobs" stays if it was chosen.
    $("r-job").value = names.includes(wanted) ? wanted : restore.jobChosen ? "" : snaps[0]?.job || "";
    renderSnaps();
    if (missing) toast("That snapshot no longer exists. Showing the newest one.");
    openFirst(linked);
  } catch (e) {
    if (restore.repo !== repo) return;
    $("snaps").replaceChildren(h("div", { className: "empty" }, h("strong", {}, "Could not list snapshots"), h("p", {}, e.message),
      h("br"), h("button", { type: "button", onclick: loadSnaps }, "Try again")));
  }
}

function dayName(t) {
  const d = new Date(t);
  const midnight = (x) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const ago = Math.round((midnight(new Date()) - midnight(d)) / 86400000);
  if (ago === 0) return "Today";
  if (ago === 1) return "Yesterday";
  const year = d.getFullYear() === new Date().getFullYear() ? undefined : "numeric";
  return d.toLocaleDateString(undefined, { weekday: "long", month: "long", day: "numeric", year });
}

/** Show files right away: the given snapshot, or the newest in the list. */
function openFirst(snap) {
  const job = $("r-job").value;
  const first = snap || restore.snaps.find((s) => !job || s.job === job);
  if (!first) return showBrowserHint();
  openSnap(first, true);
  $("snaps").querySelector('[aria-pressed="true"]')?.scrollIntoView({ block: "nearest" });
}

function renderSnaps() {
  const job = $("r-job").value;
  const list = restore.snaps.filter((s) => !job || s.job === job);
  const hosts = new Set(list.map((s) => s.hostname)).size > 1;
  let lastDay = null;
  const heading = (s) => {
    const day = dayName(s.time);
    if (day === lastDay) return [];
    lastDay = day;
    return [h("div", { className: "day" }, day)];
  };
  $("snaps").replaceChildren(...(list.length ? list.flatMap((s) => [...heading(s), h("button", {
    type: "button", className: "snap", "aria-pressed": String(restore.snap?.id === s.id), "data-id": s.id,
    onclick: () => openSnap(s) },
    h("b", {}, clock(s.time), !job && ` ${s.job}`, s === list[0] && h("em", {}, "Newest"), s.alarm && h("em", { className: "alarm" }, "Suspicious")),
    h("span", {}, [hosts && s.hostname, plural(s.stats.files, "file"), bytes(s.stats.total_bytes)].filter(Boolean).join(" · ")))])
    : [empty("No snapshots", "This repository has no restore points yet.")]));
}

function showBrowserHint() {
  $("browser").replaceChildren(empty("Choose a snapshot", "Then browse its files and pick what to restore."));
}

/** `quiet`: opened by the page itself, so do not scroll there. */
function openSnap(s, quiet = false) {
  const before = restore.snap;
  restore.snap = s;
  history.replaceState(null, "", `#restore/${encodeURIComponent(restore.repo)}/${s.id}`);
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
    s.alarm && alarmNote(s),
    h("div", { className: "machines-in", id: "machines", hidden: true }),
    h("div", { className: "files", id: "files" }),
    h("div", { className: "command", id: "command" }));
  if (overview.restoring) loadMachines(s);
  // Start in the folder that was backed up instead of at the root of the disk.
  const source = s.paths.length === 1 ? s.paths[0].replaceAll("\\", "/").replace(/^\/+/, "") : "";
  // Going through older versions of the same job: stay in the folder.
  if (before?.job !== s.job) restore.path = source;
  buildCommand();
  loadFiles();
  if (!quiet && matchMedia("(max-width: 860px)").matches) $("browser").scrollIntoView();
}

/** Why a snapshot looks like the work of ransomware, and the way to say that it is not. */
function alarmNote(s) {
  const clear = async (e) => {
    const button = e.currentTarget;
    if (!confirm("Are these files really fine? Old backups from before are then deleted again as your settings say.")) return;
    button.disabled = true;
    try {
      await api(`repositories/${encodeURIComponent(restore.repo)}/snapshots/${s.id}/trust`, { method: "POST" });
      toast("Alarm cleared");
      restore.wanted = s.id;
      loadSnaps();
    } catch (err) {
      button.disabled = false;
      toast(`Could not clear the alarm: ${err.message}`);
    }
  };
  return h("div", { className: "notice bad alarm-note", role: "alert" }, h("strong", {}, "This backup looks like the work of ransomware, or a serious mistake"),
    h("p", {}, s.alarm + "."), h("p", {}, "Look at the computer before you restore. Every older backup is kept until this is cleared: restore from one of those."),
    overview.manage ? h("button", { type: "button", onclick: clear }, "The files are fine") : h("p", {}, `If the files are fine, run: cbr trust ${s.id.slice(0, 8)}`));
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
    box.replaceChildren(query ? empty("Nothing found", "No file or folder name contains this text.") : empty("Nothing here", "In this snapshot the folder was empty or did not exist."));
    return;
  }
  const row = (e) => {
    const inherited = parentsPicked(e.path);
    const name = query ? h("span", {}, e.name, h("small", {}, "/" + e.path)) : h("span", {}, e.name);
    const save = overview.restoring && e.kind === "file" && h("button", { type: "button", className: "link get", "aria-label": `Download ${e.name}`, onclick: (ev) => downloadFile(e, ev.currentTarget) }, "Download");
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
      h("td", {}, h("div", { className: "name" }, icon(e.kind), label, save)),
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

// PowerShell and Unix shells write a quote inside quotes differently.
const quote = (s) => (/^[\w%+=:./-]+$/.test(s) ? s : `'${s.replaceAll("'", overview.windows ? "''" : `'\\''`)}'`);
/** Escape glob characters, so that a file called `a[1]*.txt` matches only itself. */
const literal = (path) => path.replace(/[*?[\]{}]/g, "[$&]").replaceAll("\\", "\\\\");

const defaultTarget = () => (overview.windows ? "C:\\restore" : "/tmp/restore");

function commandText() {
  const lines = [`cbr restore -r ${quote(restore.repo)} ${restore.snap.id.slice(0, 12)} --target ${quote(restore.original ? "/" : restore.target || defaultTarget())}`];
  for (const p of [...restore.picked].sort()) lines.push(`-i ${quote(literal(p))}`);
  if (!restore.overwrite) lines.push("--no-overwrite");
  if (restore.dry) lines.push("--dry-run");
  return lines.join(overview.windows ? " " : " \\\n  ");
}

function buildCommand() {
  restore.target ??= defaultTarget();
  const text = h("pre", { tabIndex: 0 }, commandText());
  const summary = h("h3", {});
  const note = h("p", { className: "note" });
  const update = () => {
    text.textContent = commandText();
    summary.textContent = restore.picked.size ? `Restore ${plural(restore.picked.size, "selected item")}` : "Restore the whole snapshot";
    const danger = restore.original && restore.overwrite && !restore.dry;
    note.className = "note" + (danger ? " extra warning" : "");
    note.textContent = overview.restoring && !restore.original ? "Choose a new or empty folder. Your current files are not touched, and every restored file is checked."
      : restore.dry ? "This only lists what would be restored. Turn off \"Preview only\" when the list looks right."
      : danger ? "Files that changed since this snapshot are replaced with their older version."
        : restore.original ? "Only missing files are put back. Existing files stay as they are."
          : "Your current files are not touched.";
    folder.disabled = restore.original;
  };
  const folder = h("input", { type: "text", value: restore.target, spellcheck: false, "aria-label": "Folder to restore into",
    oninput: (e) => { restore.target = e.target.value.trim(); update(); } });
  const place = (label, original) => h("label", {}, h("input", { type: "radio", name: "place", checked: restore.original === original,
    onchange: () => { restore.original = original; if (overview.restoring) buildCommand(); else update(); } }), label);
  update();
  const check = (label, get, set) => h("label", {}, h("input", { type: "checkbox", checked: get(), onchange: (e) => { set(e.target.checked); update(); } }), label);
  // From the dashboard only into a new folder: there nothing can be overwritten.
  if (overview.restoring && !restore.original) {
    const browse = h("button", { type: "button", onclick: async () => { const p = await chooseFolder(restore.target); if (p) { folder.value = restore.target = p; update(); } } }, "Browse");
    note.className = "note";
    $("command").replaceChildren(summary, h("div", { className: "row" }, place("Into a separate folder", false), folder, browse, place("Back to the original place", true)), note,
      h("div", { className: "row" }, h("button", { type: "button", className: "primary", onclick: (e) => restoreHere(e.currentTarget) }, "Restore now")));
    return;
  }
  $("command").replaceChildren(
    summary,
    h("div", { className: "row" },
      place("Into a separate folder", false), folder, place("Back to the original place", true)),
    h("div", { className: "row" },
      check("Replace changed files", () => restore.overwrite, (v) => { restore.overwrite = v; }),
      check("Preview only", () => restore.dry, (v) => { restore.dry = v; })),
    note,
    text,
    h("div", { className: "row" },
      h("button", { type: "button", className: "primary", onclick: () => copy(commandText(), text) }, "Copy command"),
      h("span", { className: "muted" }, overview.windows ? "Run it in PowerShell on the server." : "Run it in a terminal on the server.")));
}

function renderRestores(list) {
  render($("restores"), Math.floor(Date.now() / 30000) + JSON.stringify(list), () => list.length ? [h("h2", { className: "group" }, "Restores from this page"), h("div", { className: "panel set-list" }, list.map((r) => {
    const state = r.running_since ? "running" : r.last.status;
    return h("article", { className: "set-row" }, h("div", {}, h("h4", {}, jobTitle(r.name)), h("p", { className: "muted" }, r.running_since ? `Started ${relative(r.running_since)}` : `${relative(r.last.finished)}. ${r.last.messages.join(" ")}`)), status(state));
  }))] : null);
}

async function copy(value, element, done = "Command copied") {
  try {
    await navigator.clipboard.writeText(value);
    toast(done);
  } catch {
    // Browsers only allow clipboard access on https and localhost.
    getSelection().selectAllChildren(element);
    toast("Press Ctrl+C to copy the selected text");
  }
}

// ---- page ----------------------------------------------------------------

const VIEWS = ["jobs", "job", "activity", "restore", "emergency", "computers", "setup", "account"];
let view = null;

function route() {
  const wanted = location.hash.slice(1);
  if (wanted === "main") return; // skip link
  let next = VIEWS.includes(wanted) && wanted !== "job" ? wanted : "jobs";
  let name = null;
  if (wanted.startsWith("job/")) {
    try {
      name = decodeURIComponent(wanted.slice(4));
      next = "job";
    } catch { /* a damaged link: show all jobs */ }
  }
  if (wanted.startsWith("restore/")) {
    next = "restore";
    const [, repo, id] = wanted.split("/");
    if (view === "restore" && restore.snap?.id === id) return;
    try {
      restore.link = decodeURIComponent(repo);
      restore.wanted = id || null;
    } catch { /* a damaged link: show the newest snapshot */ }
    if (view === "restore" && overview) return void loadSnaps();
  }
  if (wanted.startsWith("setup")) {
    next = "setup";
    if (view === "setup" && overview) {
      scrollTo(0, 0);
      return void Promise.all([loadPeople(), loadComputers()]).then(renderSetup);
    }
    setupKey = null;
  }
  if (next === view && name === jobName) return;
  jobName = name;
  showTip(null);
  view = next;
  scrollTo(0, 0);
  for (const v of VIEWS) $("view-" + v).hidden = v !== view;
  for (const a of document.querySelectorAll("nav a")) {
    if (a.hash === "#" + (view === "job" ? "jobs" : view)) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  }
  if (overview) enterView();
}

function enterView() {
  if (view === "job") loadJob().catch(showOffline);
  if (view === "activity") loadRuns().catch(showOffline);
  if (view === "restore") loadSnaps();
  if (view === "setup") Promise.all([loadAlertsText(), loadPeople(), loadComputers()]).then(renderSetup);
  if (view === "computers") loadComputers().then(renderComputers);
  if (view === "account") { delete $("account").dataset.open; renderAccount(); }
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
      const drills = (d) => d.jobs.map((j) => ({ name: jobTitle(DRILL + j.name), running_since: j.drill.running_since, last: j.drill.last }));
      announceFinished(drills(overview), drills(data));
      const restores = (d) => d.restores.map((r) => ({ name: jobTitle(r.name), running_since: r.running_since, last: r.last }));
      announceFinished(restores(overview), restores(data));
    }
    overview = data;
    $("host").textContent = `${data.hostname} · v${data.version}`;
    $("live").className = "live on";
    $("live").textContent = "Live";
    $("offline").hidden = true;
    const bad = data.jobs.filter((j) => stateOf(j) === "failed").length;
    document.title = (bad ? `(${bad} failed) ` : "") + "Backup and Recovery";
    fillSelect($("f-job"), [...data.jobs.map((j) => j.name), ...data.jobs.filter((j) => j.drill.last).map((j) => DRILL + j.name), ...data.repositories.map((r) => CHECK + r.name)], "All jobs");
    fillSelect($("r-repo"), data.repositories.map((r) => r.name));
    $("me").hidden = !data.me.person;
    $("me").textContent = data.me.name;
    document.querySelector('nav a[href="#setup"]').hidden = data.me.person && data.me.role !== "admin";
    document.querySelector('nav a[href="#setup"]').textContent = data.manage && data.requests ? `Setup (${data.requests})` : "Setup";
    const others = document.querySelector('nav a[href="#computers"]');
    others.hidden = !data.computers?.count;
    others.textContent = data.computers?.bad ? `All computers (${data.computers.bad})` : "All computers";
    renderHealth(data.jobs, data.repositories);
    renderJobs(data.jobs);
    renderRepos(data.repositories);
    renderReadyNote(data.readiness, data.jobs);
    renderEmergency(data);
    renderRestores(data.restores);
    if (first) enterView();
    else if (view === "setup") renderSetup();
    else if (view === "computers") { await loadComputers(); renderComputers(); }
    else if (view === "activity") await loadRuns();
    else if (view === "job") await loadJob();
    if (data.jobs.some((j) => j.running_since || j.drill.running_since) || data.restores.some((r) => r.running_since) || data.repositories.some((r) => r.checking_since)) delay = 1500;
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
  signOut();
});
for (const id of ["f-job", "f-status"]) {
  $(id).addEventListener("change", () => { runLimit = 50; loadRuns().catch(showOffline); });
}
$("more").addEventListener("click", () => { runLimit = Math.min(runLimit + 100, 999); loadRuns().catch(showOffline); });
$("r-repo").addEventListener("change", loadSnaps);
$("r-job").addEventListener("change", () => { restore.jobChosen = true; restore.snap = null; renderSnaps(); openFirst(); });

$("job-search").addEventListener("input", () => overview && renderJobs(overview.jobs));
$("computer-search").addEventListener("input", () => overview && renderComputers());

function showTip(target) {
  const el = target?.closest?.("[data-tip]");
  const tip = $("tip");
  tipOwner = el || null;
  tip.hidden = !el;
  if (!el) return;
  tip.textContent = el.dataset.tip;
  const r = el.getBoundingClientRect();
  tip.style.left = Math.max(8, Math.min(r.left + r.width / 2 - tip.offsetWidth / 2, innerWidth - tip.offsetWidth - 8)) + "px";
  tip.style.top = (r.top > tip.offsetHeight + 16 ? r.top - tip.offsetHeight - 8 : r.bottom + 8) + "px";
}
document.addEventListener("mouseover", (e) => showTip(e.target));
document.addEventListener("focusin", (e) => showTip(e.target.matches(":focus-visible") ? e.target : null));
document.addEventListener("focusout", () => showTip(null));
document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });
addEventListener("hashchange", () => (/^#(token|invite)=/.test(location.hash) ? location.reload() : route()));

// In the desktop app: back to the list of computers.
if (window.cbrDesktop) {
  $("computers").hidden = false;
  $("computers").addEventListener("click", () => window.ipc.postMessage(JSON.stringify({ do: "choose" })));
}

/** The link printed by `cbr setup` signs in, or makes the first account. One with an invitation
 *  makes an account. The part behind # never leaves the browser. */
async function start() {
  const [, kind, value] = /^#(token|invite)=(.*)$/.exec(location.hash) || [];
  if (kind === "token") {
    history.replaceState(null, "", location.pathname + (window.cbrDesktop ? "" : "#setup"));
    const ways = await fetch("api/login").then((r) => r.json()).catch(() => ({}));
    if (ways.first) await signIn("", { given: value });
    else localStorage.setItem(TOKEN, value);
  } else if (kind) {
    await signIn("", { invite: value });
    history.replaceState(null, "", location.pathname);
  }
  route();
  refresh();
}
start();

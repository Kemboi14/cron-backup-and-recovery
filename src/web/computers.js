"use strict";

// The backups of other computers that report to this one. Uses the helpers of app.js and setup.js.

let computers = [], computerLinks = [];
async function loadComputers() {
  if (!overview) return;
  const none = () => [];
  [computers, computerLinks] = await Promise.all([api("computers").catch(none), overview.manage ? api("setup/computers").catch(none) : []]);
}

const COMPUTER_STATES = { silent: ["failed", "No contact"], failed: ["failed", "Failed"], warning: ["warning", "Needs attention"], never: ["never", "No backup yet"], success: ["success", "All good"] };
/** The ones whose jobs are shown stay open while the page is refreshed. */
const openComputers = new Set();

function computerJob(c, j) {
  const starting = c.starting.includes(j.name);
  const state = j.running ? "running" : j.status || "never";
  const line = [j.last_backup ? `last backup ${relative(j.last_backup)}` : "no backup yet", j.size != null && bytes(j.size), j.next_run && `next ${relative(j.next_run)}`].filter(Boolean).join(" · ");
  return h("div", { className: "set-row" },
    h("div", {}, h("h4", {}, j.name), h("p", { className: "muted" }, line), j.message && !j.running && h("p", { className: "why" }, j.message)),
    h("div", { className: "row" }, status(state), overview.operate && c.report.may_start && c.state !== "silent" && h("button", { type: "button", "aria-disabled": String(j.running || starting), "data-focus": `there-${c.id}-${j.name}`,
      "aria-label": `Run ${j.name} on ${c.name} now`, onclick: (e) => runThere(c, j.name, e.currentTarget) }, j.running ? "Running" : starting ? "Starting" : "Run now")));
}

async function runThere(c, job, button) {
  if (button.getAttribute("aria-disabled") === "true") return;
  button.setAttribute("aria-disabled", "true");
  try {
    await api(`computers/${part(c.id)}/jobs/${part(job)}/run`, { method: "POST" });
    toast(`${job} starts on ${c.name} within a minute`);
  } catch (e) {
    toast(e.message);
    button.setAttribute("aria-disabled", "false");
  }
  await loadComputers();
  renderComputers();
}

function computerRow(c) {
  const r = c.report;
  const [look, label] = COMPUTER_STATES[c.state];
  const fact = (name, value, title) => h("div", { className: "fact", title: title || "" }, h("span", {}, name), h("b", {}, value));
  const jobs = r?.jobs || [];
  const newest = jobs.map((j) => j.last_backup).filter(Boolean).sort().at(-1);
  const wrong = [
    c.state === "silent" && "It has not reported for a while. Is it on, and does cbr run there? What you see here may be old.",
    ...jobs.filter((j) => j.status === "failed" && !j.running).map((j) => `${j.name} failed${j.message ? `: ${j.message}` : ""}`),
    ...jobs.filter((j) => j.late).map((j) => `${j.name} has no recent backup`),
    ...jobs.filter((j) => j.missed && j.status !== "failed").map((j) => `${j.name} missed a scheduled run`),
    ...(r?.damaged || []).map((d) => `The check of the repository ${d} failed`),
    ...(r?.problems || []).map((p) => `Emergency: ${p}`),
  ].filter(Boolean);
  const more = jobs.length > 0 && h("details", { open: openComputers.has(c.id), ontoggle: (e) => (e.target.open ? openComputers.add(c.id) : openComputers.delete(c.id)) },
    h("summary", { "data-focus": "jobs-" + c.id }, plural(jobs.length, "job")), h("div", { className: "set-list" }, jobs.map((j) => computerJob(c, j))));
  return h("article", { className: "job computer" },
    h("div", { className: "who" }, h("h3", {}, c.name), h("div", { className: "sub" }, r ? `${r.system} · cbr ${r.version}${c.outdated ? ", update it" : ""}` : "Has not reported yet")),
    h("div", { className: "state" }, h("span", { className: "status " + look }, icon(look), label)),
    fact("Last backup", newest ? relative(newest) : "None yet", newest && when(newest)),
    fact("Last contact", relative(c.seen), when(c.seen)),
    fact("Size", bytes(jobs.reduce((sum, j) => sum + (j.size || 0), 0))),
    h("div", { className: "act" }, r?.address?.startsWith("https://") && h("a", { className: "button", href: r.address, target: "_blank", rel: "noopener noreferrer", "aria-label": `Open ${c.name}` }, "Open")),
    wrong.length > 0 && h("div", { className: "extra " + (look === "failed" ? "failed" : "warning") }, wrong.join("\n")), more);
}

function renderComputers() {
  const count = (...states) => computers.filter((c) => states.includes(c.state)).length;
  const [bad, warned] = [count("silent", "failed"), count("warning")];
  const first = bad + warned === 1 ? "It is first in the list." : "They are first in the list.";
  const [state, line, about] = bad ? ["failed", `${plural(bad, "computer needs", "computers need")} help`, first]
    : warned ? ["warning", `${plural(warned, "computer needs", "computers need")} attention`, first]
      : ["success", "All computers are fine", "Each one reported lately, and its last backups worked."];
  const query = $("computer-search").value.trim().toLowerCase();
  $("computer-search").hidden = computers.length < 7;
  const shown = computers.filter((c) => !query || [c.name, c.report?.system || "", ...(c.report?.jobs || []).map((j) => j.name)].some((t) => t.toLowerCase().includes(query)));
  render($("computers-head"), state + bad + warned + computers.length, () => computers.length ? h("div", { className: "say " + state }, icon(state), h("div", {}, h("h2", {}, line), h("p", {}, about))) : null);
  render($("computers-list"), Math.floor(Date.now() / 30000) + query + overview.operate + JSON.stringify(shown), () => shown.length
    ? [heads("Computer", "State", "Last backup", "Last contact", "Size", ""), ...shown.map(computerRow)]
    : computers.length ? empty("Nothing found", "No computer, system or job contains this text.")
      : h("div", { className: "empty" }, h("strong", {}, "No other computers yet"), "See the backups of all your computers here.",
        overview.manage && h("p", {}, h("a", { className: "button primary", href: "#setup/computers" }, "Add computers"))));
}

// ---- in Setup ------------------------------------------------------------

/** Make a command with which other computers join. */
function computersForm() {
  const count = h("input", { type: "number", min: 1, max: 1000, value: 1, autofocus: true });
  const box = h("div", {});
  box.append(formOf([group(null, null, field("How many computers", count, "All of them can use the same command."),
    h("p", { className: "help" }, "cbr must be installed on them. They connect to this computer, never the other way round, so their firewalls can stay closed."))],
  [mainButton("Make the command"), cancel()], (f) => f.busy("Making…", async () => {
    if (!/^\d+$/.test(count.value) || count.value < 1 || count.value > 1000) throw new Error("Choose a number from 1 to 1000.");
    const outside = location.protocol === "https:" && !/^(localhost|127\.[\d.]+|\[::1\])$/.test(location.hostname);
    if (!outside && !overview.address) throw new Error("Other computers cannot reach this one yet. First run on it: cbr https --on. Then restart cbr.");
    const r = await api("setup/computers", { method: "POST", body: JSON.stringify({ count: Number(count.value) }) });
    // The address that works for you probably works for others. The certificate is only the same on the same port.
    const direct = outside && r.address && new URL(r.address).port === location.port;
    const link = `${outside ? location.origin + location.pathname : r.address}#join=${r.code}${r.print && (direct || !outside) ? "." + r.print : ""}`;
    const command = `cbr join "${link}"`;
    const shown = h("p", { className: "password", tabIndex: 0 }, command);
    box.replaceChildren(h("section", { className: "panel form-part" }, h("h3", {}, "Run this on the other computer"), shown,
      h("p", { className: "help" }, `On Linux and Mac with sudo in front, on Windows in a terminal opened as administrator. It works for ${plural(Number(count.value), "computer")} within 7 days and is not shown again.`),
      h("p", { className: "help" }, "Add --watch-only at the end if this computer must not be able to start backups there."),
      h("div", { className: "row" }, h("button", { type: "button", className: "primary", onclick: () => copy(command, shown) }, "Copy"), h("a", { className: "button", href: "#computers" }, "Done"))));
  })));
  return [...title("Add computers", "Their backups then appear here too, with a message when one fails or a computer goes silent."), box];
}

const computerRows = (row) => [
  ...computerLinks.map((l) => row("Open link", `for ${plural(l.left, "computer")} · by ${l.by} · ends ${relative(l.until)}`, h("button", { type: "button", "aria-label": "Take back the link for computers", onclick: () => dropComputer("links/" + part(l.id), "The link does not work any more") }, "Take back"))),
  ...computers.map((c) => row(c.name, `${COMPUTER_STATES[c.state][1]} · last contact ${relative(c.seen)}`, h("button", { type: "button", "aria-label": `Remove ${c.name}`, onclick: async () => {
    if (await confirmBox(`Remove ${c.name}?`, "It is not shown here any more. Its backups go on as before.", "Remove")) dropComputer(part(c.id), `${c.name} removed`);
  } }, "Remove"))),
];

async function dropComputer(path, message) {
  try { await api("setup/computers/" + path, { method: "DELETE" }); toast(message); } catch (e) { toast(e.message); }
  await loadComputers();
  renderSetup();
}

"use strict";

// Signing in, the own account, people and the audit log. Uses the helpers of app.js and setup.js.

const ROLES = [
  ["viewer", "Viewer: sees jobs, results and file names"],
  ["operator", "Operator: also starts backups, checks and drills"],
  ["restorer", "Restorer: also restores and downloads backed-up files"],
  ["admin", "Administrator: everything, also settings and people"],
];
const roleName = (role) => ROLES.find(([r]) => r === role)?.[1].split(":")[0] || role;
const codeInput = (props) => h("input", { type: "text", inputMode: "text", autocomplete: "one-time-code", spellcheck: false, maxLength: 24, ...props });

// ---- signing in ----------------------------------------------------------

/** Ask for a name and password, or for the access token where there are no people.
 *  `invite` is the code of an invitation, `given` the access token from the link of `cbr setup`. */
async function askSignIn(message, { invite, given } = {}) {
  const ways = await fetch("api/login").then((r) => r.json()).catch(() => ({}));
  return new Promise((resolve) => {
    let joining = !!(ways.first || invite); // nobody has an account yet: make the first one
    let byToken = !ways.users && !joining;
    let coded = false;
    let mailed = false; // a code for a new account is on its way
    const byMail = () => joining && !invite && !ways.first && ways.domains?.length > 0;
    const user = h("input", { type: "text", autocomplete: "username", autocapitalize: "none", spellcheck: false });
    const password = h("input", { type: "password", autocomplete: "current-password" });
    const fresh = secret();
    const reveal = tick("Show password", false, null, () => { fresh.type = password.type = reveal.box.checked ? "text" : "password"; });
    let named = false; // someone wants to give a name although it is not needed
    const nameless = () => !named && !invite && (joining ? !!ways.first : !!ways.alone);
    const code = codeInput();
    const codeLabel = h("span", {});
    const userLabel = h("span", {});
    const token = h("input", { type: "password", autocomplete: "off" });
    const stay = ways.stay_days > 0 && tick("Keep me signed in", !!window.cbrDesktop, `For ${plural(ways.stay_days, "day")}. Only on a computer that is yours.`);
    const problem = h("p", { className: "error", role: "alert" }, message);
    const about = h("p", {});
    const button = h("button", { className: "primary" }, "Sign in");
    const rows = { user: h("label", {}, userLabel, user), password: h("label", {}, "Password", password),
      fresh: h("label", {}, "Password, at least 10 characters", fresh), reveal,
      code: h("label", {}, codeLabel, code), token: h("label", {}, "Access token", token), ...(stay && { stay }) };
    const swap = h("button", { type: "button", className: "link", onclick: () => { byToken = !byToken; joining = !byToken && !ways.users; coded = false; problem.textContent = ""; show(); } });
    const other = h("button", { type: "button", className: "link", onclick: () => { named = true; problem.textContent = ""; show(); } });
    const forgot = h("details", {}, h("summary", {}, "Forgot your password?"),
      h("p", { className: "help" }, "Another administrator can give you a new one under Setup. Or set one on the computer that runs cbr. On Linux and Mac:"),
      h("code", { className: "key" }, "sudo cbr user password"),
      h("p", { className: "help" }, "On Windows, in PowerShell as administrator:"),
      h("code", { className: "key" }, "& 'C:\\Program Files\\cbr\\cbr.exe' -c C:\\ProgramData\\cbr\\cbr.toml user password"),
      h("p", { className: "help" }, "If there are several people, add your name at the end."));
    const later = h("button", { type: "button", className: "link", hidden: !given, onclick: () => done(given) }, "Not now");
    const join = h("button", { type: "button", className: "link", onclick: () => { joining = !joining; invite = null; byToken = coded = mailed = false; problem.textContent = ""; show(); } });
    const show = () => {
      userLabel.textContent = byMail() ? "Your mail address" : "User";
      codeLabel.textContent = mailed ? "Code from the mail" : "Code from the app, or a spare code";
      user.readOnly = mailed;
      rows.user.hidden = byToken || coded || nameless();
      rows.password.hidden = byToken || coded || joining;
      rows.fresh.hidden = !joining;
      reveal.hidden = byToken || coded;
      forgot.hidden = byToken || coded || joining;
      other.hidden = byToken || coded || !nameless();
      other.textContent = joining ? "Choose a name too" : "Sign in as someone else";
      rows.code.hidden = byToken || !(coded || mailed);
      rows.token.hidden = !byToken && !(joining && ways.first && !invite && !given);
      if (stay) stay.hidden = byToken || coded || (joining && !ways.first && !invite && !byMail());
      heading.textContent = joining ? (nameless() ? "Set a password" : "Create an account") : "Sign in";
      button.textContent = byMail() && !mailed ? "Send me a code" : joining ? (nameless() ? "Continue" : "Create account") : "Sign in";
      swap.textContent = !byToken ? "Use the access token" : ways.users ? "Sign in with a name" : "Create an account";
      const only = nameless() && !joining; // nothing but the password, until it is someone else
      swap.hidden = only || !!(invite || given) || (!ways.users && !ways.first);
      join.textContent = joining ? "I have an account" : "Create an account";
      join.hidden = only || byToken || !(ways.sign_up || (invite && ways.users));
      about.textContent = byToken ? "Enter the access token that `cbr setup` prints on the server.".replaceAll("`", "") : coded ? nameless() ? "Two-step sign-in" : `Two-step sign-in for ${user.value.trim()}`
        : joining && invite ? "You are invited. Choose a name and a password, and you are in."
        : mailed ? `A code is on its way to ${user.value.trim()}. Look in the spam folder too.`
        : byMail() ? `For people with a mail address at ${ways.domains.join(" or ")}. You get a code by mail.`
        : joining && given ? "Welcome. It protects your backups and their settings. You need it to open this page again."
        : joining ? (ways.first ? "You are the first one here. The access token shows that this is your server: cbr setup prints it." : "An administrator approves it before you can sign in.") : "";
      about.hidden = !about.textContent;
      (byToken ? token : coded || mailed ? code : !rows.token.hidden ? token : !nameless() ? user : joining ? fresh : password).focus();
    };
    const heading = h("h2", {});
    const form = h("form", { method: "dialog", noValidate: true }, heading, about, Object.values(rows), problem, button, other, join, swap, later, forgot);
    const dialog = h("dialog", { "aria-label": "Sign in" }, form);
    dialog.addEventListener("cancel", (e) => e.preventDefault()); // nothing to see without signing in
    const done = (value) => {
      localStorage.setItem(TOKEN, value);
      dialog.close();
      dialog.remove();
      resolve();
    };
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      if (byToken) return token.value.trim() ? done(token.value.trim()) : token.focus();
      if (button.disabled) return;

      button.disabled = true;
      problem.textContent = "";
      try {
        if (joining) {
          const res = await fetch("api/signup", { method: "POST", headers: { "X-CBR": "1", "Content-Type": "application/json" },
            body: JSON.stringify({ user: nameless() ? "" : user.value.trim(), password: fresh.value, invite: invite || null, token: ways.first && !invite ? given || token.value.trim() : null, code: mailed ? code.value.trim() : null, stay: !!stay && stay.box.checked }) });
          const body = await res.json().catch(() => ({}));
          if (!res.ok) return void (problem.textContent = sentence(body.error || `the server answered ${res.status}`));
          if (body.token) return done(body.token);
          if (body.code_sent) {
            mailed = true;
            code.value = "";
            return show();
          }
          joining = false;
          fresh.value = "";
          show();
          about.textContent = "Your request is sent. You can sign in here as soon as an administrator has approved it.";
          about.hidden = false;
          return;
        }
        const res = await fetch("api/login", { method: "POST", headers: { "X-CBR": "1", "Content-Type": "application/json" },
          body: JSON.stringify({ user: nameless() ? "" : user.value.trim(), password: password.value, code: coded ? code.value.trim() : null, stay: !!stay && stay.box.checked }) });
        const body = await res.json().catch(() => ({}));
        if (res.ok) return done(body.token);
        if (body.needs_code) coded = true;
        else problem.textContent = sentence(body.error || `the server answered ${res.status}`);
        code.value = "";
      } catch {
        problem.textContent = "The cbr daemon is not reachable.";
      } finally {
        button.disabled = false;
      }
      show();
    });
    document.body.append(dialog);
    dialog.showModal();
    show();
  });
}
const sentence = (s) => s.charAt(0).toUpperCase() + s.slice(1) + (/[.!?]$/.test(s) ? "" : ".");

async function signOut() {
  await api("logout", { method: "POST" }).catch(() => {});
  localStorage.removeItem(TOKEN);
  location.reload();
}

// ---- two-step sign-in ----------------------------------------------------

function qrPicture(rows) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  const size = rows.length + 8; // a white border of 4 is part of the code
  svg.setAttribute("viewBox", `0 0 ${size} ${size}`);
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", "QR code for the authenticator app");
  svg.setAttribute("shape-rendering", "crispEdges");
  const path = (fill, d) => {
    const p = document.createElementNS(ns, "path");
    p.setAttribute("fill", fill);
    p.setAttribute("d", d);
    svg.append(p);
  };
  path("#fff", `M0 0h${size}v${size}H0z`);
  path("#000", rows.flatMap((row, y) => [...row].map((c, x) => (c === "#" ? `M${x + 4} ${y + 4}h1v1h-1z` : ""))).join(""));
  svg.classList.add("qr");
  return svg;
}

/** The steps to switch it on. `done` is called when the spare codes are saved. */
async function twoStepSteps(done) {
  const offer = await api("account/two-step", { method: "POST" });
  const password = secret({ autocomplete: "current-password" });
  const code = codeInput({ inputMode: "numeric" });
  const box = h("div", {});
  const form = formOf([
    h("ol", { className: "steps" },
      h("li", {}, h("p", {}, "Scan this with an authenticator app, such as Google Authenticator, Microsoft Authenticator or Aegis."), qrPicture(offer.picture),
        h("details", {}, h("summary", {}, "No camera?"), h("p", { className: "help" }, "Type this key into the app: "), h("code", { className: "key" }, offer.secret.match(/.{4}/g).join(" ")))),
      h("li", {}, field("Code that the app shows now", code)),
      h("li", {}, field("Your password", password))),
  ], [mainButton("Switch on")], (f) => f.busy("Checking…", async () => {
    const { codes } = await api("account/two-step", { method: "PUT", body: JSON.stringify({ password: password.value, secret: offer.secret, code: code.value.replaceAll(" ", "") }) });
    const list = h("pre", { className: "sample", tabIndex: 0 }, codes.join("\n"));
    box.replaceChildren(h("h3", {}, "Keep these spare codes"),
      h("p", { className: "help" }, "Each works once instead of the app, for the day the phone is lost. They are not shown again. Print them, or keep them in a password manager."),
      list, h("div", { className: "row" }, h("button", { type: "button", onclick: () => copy(codes.join("\n"), list, "Codes copied") }, "Copy"),
        h("button", { type: "button", className: "primary", onclick: done }, "I have saved them")));
  }));
  box.append(form);
  return box;
}

let forcing = false;
/** The server wants two-step sign-in before anything else. */
async function forceTwoStep() {
  if (forcing) return;
  forcing = true;
  const el = h("dialog", { className: "wide", "aria-label": "Two-step sign-in" }, h("h2", {}, "Set up two-step sign-in"),
    h("p", { className: "about" }, "It is required here. From now on you need your password and a code from your phone."),
    await twoStepSteps(() => location.reload()), h("button", { type: "button", className: "link", onclick: signOut }, "Sign out"));
  el.addEventListener("cancel", (e) => e.preventDefault());
  document.body.append(el);
  el.showModal();
}

// ---- the own account -----------------------------------------------------

/** Where this person is signed in. Returns the panel and a function that loads it again. */
function devicesPanel() {
  const list = h("div", { className: "devices" });
  const others = h("button", { type: "button", hidden: true, onclick: (e) => end(e.target, "account/sessions", "Signed out everywhere else") }, "Sign out everywhere else");
  const end = async (button, path, message) => {
    button.disabled = true;
    try {
      await api(path, { method: "DELETE" });
      toast(message);
    } catch (e) {
      toast(e.message);
    }
    button.disabled = false;
    fill();
  };
  const fill = async () => {
    try {
      const all = await api("account/sessions");
      list.replaceChildren(...all.map((s) => h("div", { className: "set-row" },
        h("div", {}, h("h4", {}, s.device), h("p", { className: "help" }, [s.current ? "This device" : `Last used ${relative(s.seen)}`, `from ${s.from}`, `signed in until ${when(s.until)}${s.stay ? "" : " or a restart"}`].join(" · "))),
        !s.current && h("button", { type: "button", "aria-label": `Sign out ${s.device}`, onclick: (e) => end(e.target, "account/sessions/" + part(s.id), `${s.device} is signed out`) }, "Sign out"))));
      others.hidden = !all.some((s) => !s.current);
    } catch (e) {
      list.replaceChildren(h("p", { className: "notice bad" }, e.message));
    }
  };
  fill();
  return [h("section", { className: "panel form-part two-step" }, h("h3", {}, "Your devices"),
    h("p", { className: "help" }, "Sign out what you do not know or use any more, and then change your password if someone else may know it."), list, others), fill];
}

async function renderAccount() {
  const box = $("account");
  if (box.dataset.open) return; // forms are built once
  box.dataset.open = "1";
  let a;
  try {
    a = await api("account");
  } catch (e) {
    delete box.dataset.open;
    return box.replaceChildren(h("p", { className: "notice bad" }, e.message));
  }
  const again = () => { delete box.dataset.open; return renderAccount(); };
  if (!a.person) {
    return box.replaceChildren(...title("Account", localStorage.getItem(TOKEN) ? "You are signed in with the access token. Everyone who has it can do everything, and the audit log cannot tell them apart." : "Nobody needs to sign in here, because only this computer can open the page."),
      overview.manage ? h("a", { className: "button primary", href: "#setup/person" }, "Add a person") : h("p", { className: "muted" }, "Add people on the server with: cbr user password"));
  }
  const current = secret({ autocomplete: "current-password" }), first = secret(), second = secret();
  const passwords = formOf([group("Password", null, field("Current password", current), field("New password", first, "At least 10 characters."), field("New password again", second))],
    [mainButton("Change password")], (f) => f.busy("Saving…", async () => {
      if (first.value !== second.value) throw new Error("The two new passwords are different.");
      const { token } = await api("account/password", { method: "PUT", body: JSON.stringify({ current: current.value, new: first.value }) });
      localStorage.setItem(TOKEN, token);
      for (const i of [current, first, second]) i.value = "";
      toast("Password changed. You are signed out everywhere else");
      fillDevices();
    }));
  const [devices, fillDevices] = devicesPanel();
  const two = h("section", { className: "panel form-part two-step" }, h("h3", {}, "Two-step sign-in"));
  if (a.two_step) {
    const password = secret({ autocomplete: "current-password" });
    two.append(h("p", {}, h("span", { className: "status success" }, icon("success"), "On")),
      h("p", { className: "help" }, `${plural(a.spare_codes, "spare code")} left. To get new ones or to use another phone, switch it off and on again.`),
      formOf([field("Your password", password)], [mainButton("Switch off")], (f) => f.busy("Switching off…", async () => {
        await api("account/two-step", { method: "DELETE", body: JSON.stringify({ password: password.value }) });
        toast("Two-step sign-in is off");
        again();
      })));
  } else {
    two.append(h("p", { className: "help" }, "A stolen password is then not enough: signing in also needs a code from your phone."),
      h("button", { type: "button", onclick: async (e) => {
        try { e.target.replaceWith(await twoStepSteps(() => { toast("Two-step sign-in is on"); again(); })); } catch (err) { toast(err.message); }
      } }, "Set up"));
  }
  box.replaceChildren(...title(a.name, ROLES.find(([r]) => r === a.role)[1] + "."), h("div", { className: "account" }, passwords, two, devices));
}

// ---- people --------------------------------------------------------------

let people = [], waiting = [], invites = [];
async function loadPeople() {
  if (overview?.manage) [people, waiting, invites] = await Promise.all(["users", "requests", "invites"].map((p) => api(p).catch(() => [])));
}

/** Decide about someone who made an account on the sign-in page. */
function requestForm(name) {
  const r = waiting.find((x) => x.name === name);
  if (!r) return [empty("Nobody with this name is waiting", "Go back to Setup.")];
  const role = select(ROLES, "viewer");
  const path = "requests/" + part(name);
  const el = formOf([group(null, null, field("Role", role), h("p", { className: "help" }, "Approve only people you know: ask them whether this was them. Restorers and administrators can read everything that is in the backups."))],
    [mainButton("Approve"), h("button", { type: "button", className: "danger", onclick: async () => {
      try { await api(path, { method: "DELETE" }); toast(`${name} gets no account`); location.hash = "setup"; } catch (e) { toast(e.message); }
    } }, "Decline"), cancel()], (f) => f.busy("Saving…", async () => {
      await api(path, { method: "POST", body: JSON.stringify({ role: role.value }) });
      toast(`${name} can sign in now`);
      location.hash = "setup";
    }));
  return [...title(name, `Asked for an account ${relative(r.asked)}, from ${r.from}.`), el];
}

/** Who may create an account on the sign-in page. */
async function signUpForm() {
  const now = await api("setup/sign-up");
  const who = select([["ask", "Anyone, after an administrator approves it"], ["domains", "Only people with a mail address at my domains"], ["none", "Nobody: only by invitation"]],
    !now.open ? "none" : now.domains.length ? "domains" : "ask", { autofocus: true, onchange: () => show() });
  const domains = text(now.domains.join(", "), { placeholder: "example.com", autocapitalize: "none" });
  const role = select(ROLES.filter(([r]) => r !== "admin"), now.role);
  const more = h("div", { className: "stack" }, field("Domains", domains, "The part after the @. Separate several with commas."), field("They become", role, "You can change it for each person later."),
    h("p", { className: "help" }, "cbr sends each new address a code, so nobody can use the address of someone else. After that they are in at once."),
    !now.mail && h("p", { className: "notice" }, "First set up e-mail under ", h("a", { href: "#setup/alerts" }, "Alerts"), ", so that cbr can send the codes."));
  const show = () => { more.hidden = who.value !== "domains"; };
  show();
  return [...title("New accounts", "Who can create an account on the sign-in page. People who have an account keep it."),
    formOf([group(null, null, field("Who", who), more)], [mainButton("Save"), cancel()], (f) => f.busy("Saving…", async () => {
      const list = who.value === "domains" ? domains.value.split(/[\s,;]+/).filter(Boolean) : [];
      if (who.value === "domains" && !list.length) throw new Error("Enter at least one domain.");
      await send("PUT", "sign-up", { open: who.value !== "none", domains: list, role: role.value });
      toast("Saved");
      location.hash = "setup";
    }))];
}

/** Make a link with which one person can make an account. */
function inviteForm() {
  const role = select(ROLES, "viewer", { autofocus: true });
  const box = h("div", {});
  box.append(formOf([group(null, null, field("Role", role), h("p", { className: "help" }, "You get a link to send. Whoever opens it chooses a name and a password and is in at once. Restorers and administrators can read everything that is in the backups."))],
    [mainButton("Make a link"), h("a", { className: "cancel", href: "#setup/person" }, "Add someone yourself instead"), cancel()], (f) => f.busy("Making…", async () => {
      const r = await api("invites", { method: "POST", body: JSON.stringify({ role: role.value }) });
      const here = /^(localhost|127\.[\d.]+|\[::1\])$/.test(location.hostname);
      const link = (here && r.address ? r.address : location.origin + location.pathname) + "#invite=" + r.code;
      const shown = h("p", { className: "password", tabIndex: 0 }, link);
      box.replaceChildren(h("section", { className: "panel form-part" }, h("h3", {}, "Send this link to one person"), shown,
        h("p", { className: "help" }, `It works once, within ${plural(r.days, "day")}, and is not shown again. Send it in a way that only this person can read.`),
        here && !r.address && h("p", { className: "notice" }, "This link opens on this computer only. For other computers, first run on this one: cbr https --on"),
        here && r.address && h("p", { className: "help" }, "Unless you gave cbr a certificate of your own, the browser warns about it the first time."),
        h("div", { className: "row" }, h("button", { type: "button", className: "primary", onclick: () => copy(link, shown, "Link copied") }, "Copy link"), h("a", { className: "button", href: "#setup" }, "Done"))));
    })));
  return [...title("Invite someone"), box];
}

const inviteRow = (row) => (i) => row("Open invitation", `${roleName(i.role)} · by ${i.by} · ends ${relative(i.until)}`, h("button", { type: "button", "aria-label": `Take back the invitation for a ${roleName(i.role)}`, onclick: async () => {
  try { await api("invites/" + part(i.id), { method: "DELETE" }); toast("The link does not work any more"); } catch (e) { toast(e.message); }
  await loadPeople();
  renderSetup();
} }, "Take back"));

const peopleRows = (row, link) => [...invites.map(inviteRow(row)), ...waiting.map((r) => row(r.name, `asks for an account · ${relative(r.asked)} · from ${r.from}`, link("#setup/request/" + part(r.name), "Review", r.name))), ...(people.length ? people.map((p) => row(p.name, [roleName(p.role), p.two_step ? "two-step sign-in" : "password only", p.last_seen ? `last here ${relative(p.last_seen)}` : "never signed in"].join(" · "),
  overview.me.person && overview.me.name === p.name ? h("a", { className: "button", href: "#account" }, "Your account") : link("#setup/person/" + part(p.name), "Change", p.name)))
  : [empty("Only the access token so far", "Give everyone a name and a role. Then the audit log shows who did what.")])];

function personForm(name) {
  const p = people.find((x) => x.name === name);
  if (name && !p) return [empty("Nobody with this name", "Go back to Setup.")];
  const who = text("", { autocapitalize: "none", autofocus: true });
  const role = select(ROLES, p?.role || "viewer");
  const password = secret();
  const make = h("button", { type: "button", onclick: () => { password.type = "text"; password.value = [...crypto.getRandomValues(new Uint8Array(16))].map((b) => "abcdefghjkmnpqrstuvwxyz23456789"[b % 31]).join("").match(/.{4}/g).join("-"); } }, "Make one");
  const note = h("p", { className: "help" }, "Restorers and administrators can read everything that is in the backups, and write files on this computer as the user that runs cbr.");
  const reset = p?.two_step && tick("Switch two-step sign-in off", false, "For someone who lost the phone and the spare codes.");
  const el = formOf([group(null, null, !p && field("Name", who), field("Role", role), note,
    field(p ? "New password" : "Password", password, p ? "Leave this empty to keep the old one. A new one signs this person out everywhere." : "At least 10 characters. They can change it after signing in.", make), reset)],
  [mainButton(p ? "Save" : "Add"), p && h("button", { type: "button", className: "danger", onclick: async () => {
    if (!await confirmBox(`Delete ${name}?`, "This person is signed out at once and cannot come in again.", "Delete")) return;
    try { await api("users/" + part(name), { method: "DELETE" }); toast(`${name} deleted`); location.hash = "setup"; } catch (e) { toast(e.message); }
  } }, "Delete"), cancel()].filter(Boolean), (f) => f.busy("Saving…", async () => {
    if (p) await api("users/" + part(name), { method: "PUT", body: JSON.stringify({ role: role.value === p.role ? null : role.value, password: password.value || null, reset_two_step: !!reset?.box?.checked }) });
    else await api("users", { method: "POST", body: JSON.stringify({ name: who.value.trim(), role: role.value, password: password.value }) });
    toast(p ? "Saved" : `${who.value.trim()} can sign in now`);
    location.hash = "setup";
  }));
  return [...title(p ? name : "Add a person"), el];
}

// ---- audit log -----------------------------------------------------------

async function auditPage(limit = 100) {
  const { entries, problem } = await api("audit?limit=" + limit);
  const find = h("input", { type: "search", placeholder: "Find a person or action", "aria-label": "Find a person or action", oninput: () => fill() });
  const body = h("tbody", {});
  const fill = () => {
    const q = find.value.trim().toLowerCase();
    const shown = entries.filter((e) => !q || [e.who, e.from, e.action, e.target].some((t) => t?.toLowerCase().includes(q)));
    body.replaceChildren(...shown.map((e) => h("tr", {},
      h("td", { className: "nowrap" }, when(e.time)), h("td", {}, h("b", {}, e.who), h("small", {}, e.from)),
      h("td", {}, sentence(e.action).slice(0, -1), e.target && h("small", {}, e.target)), h("td", {}, e.ok ? "" : h("span", { className: "status failed" }, icon("failed"), "Refused or failed")))));
    if (!shown.length) body.append(h("tr", {}, h("td", { colSpan: 4 }, empty("Nothing found", entries.length ? "No line contains this text." : "Sign-ins and changes appear here."))));
  };
  fill();
  const more = entries.length === limit && h("button", { type: "button", onclick: async () => {
    try { const page = await auditPage(limit * 5); $("setup").replaceChildren($("setup").firstChild, ...page); } catch (e) { toast(e.message); }
  } }, "Show older lines");
  return [...title("Audit log", "Every sign-in and every change made here or with cbr user, newest first."),
    problem && h("p", { className: "notice bad", role: "alert" }, `Someone may have changed the log: ${problem}`),
    h("div", { className: "filters" }, find), h("div", { className: "panel audit" }, h("table", {}, h("thead", {}, h("tr", {}, ["Time", "Who", "What", ""].map((t) => h("th", { scope: "col" }, t)))), body)), more].filter(Boolean);
}

//! Telling people about job results: webhooks, chat services and e-mail.

use crate::config::{expand_env, Config, EmailConfig, MailSecurity, WebhookOn};
use crate::drill::DRILL_PREFIX;
use crate::readiness::{self, Level};
use crate::scheduler::{self, JobRun, Status, CHECK_PREFIX, RESTORE_PREFIX};
use anyhow::{Context, Result};
use chrono::{Duration as Days, Local, Utc};
use humansize::{format_size, BINARY};
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{json, Value};
use std::fmt::Write;
use std::time::Duration;
use tracing::warn;

/// Longest message for chat services, which refuse longer ones.
const CHAT_LIMIT: usize = 1800;

/// Check the settings without contacting the server.
pub fn check(mail: &EmailConfig) -> Result<()> {
    anyhow::ensure!(!mail.to.is_empty(), "`to` needs at least one address");
    for a in std::iter::once(&mail.from).chain(&mail.to) {
        a.parse::<Mailbox>().with_context(|| format!("'{a}' is not an e-mail address"))?;
    }
    if let Some(expr) = &mail.report_schedule {
        scheduler::parse_schedule(expr).context("invalid report_schedule")?;
    }
    Ok(())
}

/// "Backup of documents failed" and the like.
fn title(run: &JobRun) -> String {
    let what = match (run.job.strip_prefix(CHECK_PREFIX), run.job.strip_prefix(DRILL_PREFIX), run.job.strip_prefix(RESTORE_PREFIX)) {
        (Some(repo), ..) => format!("Check of {repo}"),
        (_, Some(job), _) => format!("Restore drill of {job}"),
        (.., Some(what)) => format!("Restore of {what}"),
        _ => format!("Backup of {}", run.job),
    };
    let result = match run.status {
        Status::Success => "succeeded",
        Status::Warning => "finished with warnings",
        Status::Failed => "failed",
    };
    format!("{what} {result} on {}", run.hostname)
}

fn details(run: &JobRun) -> String {
    let mut t = String::new();
    let time = run.started.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    let _ = writeln!(t, "Started {time}, took {} seconds", (run.finished - run.started).num_seconds());
    if let Some(s) = &run.stats {
        let _ = writeln!(t, "{} files, {}, {} uploaded", s.files, format_size(s.total_bytes, BINARY), format_size(s.stored_bytes, BINARY));
    }
    for m in &run.messages {
        let _ = writeln!(t, "{m}");
    }
    t
}

/// What to post. Chat services want their own format; everything else gets `whole`.
fn payload(url: &str, title: &str, details: &str, whole: Value) -> Value {
    let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_lowercase)).unwrap_or_default();
    let is = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    let text = || format!("{title}\n{details}").chars().take(CHAT_LIMIT).collect::<String>();
    if is("slack.com") || is("chat.googleapis.com") {
        json!({ "text": text() })
    } else if is("discord.com") || is("discordapp.com") {
        // Names in the text must not notify anyone.
        json!({ "content": text(), "allowed_mentions": { "parse": [] } })
    } else if is("office.com") || is("logic.azure.com") || is("powerplatform.com") {
        json!({ "type": "message", "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "content": { "type": "AdaptiveCard", "version": "1.4", "body": [{ "type": "TextBlock", "wrap": true, "text": text() }] }
        }]})
    } else {
        whole
    }
}

/// Say something that is not about a run of this computer, in every way that is configured.
pub async fn tell(config: &Config, event: &str, title: &str, text: &str) {
    if let Some(url) = &config.general.webhook_url {
        let whole = json!({ "event": event, "hostname": crate::repo::hostname(), "title": title, "text": text });
        if let Err(e) = post(url, title, text, whole).await {
            warn!("webhook notification failed: {e:#}");
        }
    }
    if let Some(mail) = &config.email {
        if let Err(e) = send(mail, title, text.into()).await {
            warn!("e-mail notification failed: {e:#}");
        }
    }
}

/// Report a finished run in every way that is configured. Problems only end up in the log.
pub async fn finished(config: &Config, run: &JobRun) {
    let name = run.job.strip_prefix(DRILL_PREFIX).unwrap_or(&run.job);
    let job = config.jobs.get(name);
    let wanted = |when: WebhookOn| when == WebhookOn::Always || run.status != Status::Success;
    let url = job.and_then(|j| j.webhook_url.as_ref()).or(config.general.webhook_url.as_ref());
    if let Some(url) = url.filter(|_| wanted(job.and_then(|j| j.webhook_on).unwrap_or(config.general.webhook_on))) {
        if let Err(e) = webhook(url, run).await {
            warn!("webhook notification failed: {e:#}");
        }
    }
    if let Some(mail) = config.email.as_ref().filter(|m| wanted(m.on)) {
        if let Err(e) = send(mail, &title(run), details(run)).await {
            warn!("e-mail notification failed: {e:#}");
        }
    }
}

pub async fn webhook(url: &str, run: &JobRun) -> Result<()> {
    post(url, &title(run), &details(run), json!(run)).await
}

async fn post(url: &str, title: &str, details: &str, whole: Value) -> Result<()> {
    let url = expand_env(url)?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    let body = payload(&url, title, details, whole);
    let mut attempt = 1;
    loop {
        let res = client.post(&url).json(&body).send().await.and_then(|r| r.error_for_status());
        let err = match res {
            Ok(_) => return Ok(()),
            // Webhook URLs often contain a secret: keep them out of the log.
            Err(e) => e.without_url(),
        };
        // A 4xx answer will not change by asking again.
        if attempt == 3 || err.status().is_some_and(|s| s.is_client_error()) {
            return Err(err.into());
        }
        tokio::time::sleep(Duration::from_secs(2 * attempt)).await;
        attempt += 1;
    }
}

pub async fn send(mail: &EmailConfig, subject: &str, body: String) -> Result<()> {
    let mut message = Message::builder().from(mail.from.parse()?).subject(subject);
    for to in &mail.to {
        message = message.to(to.parse()?);
    }
    let message = message.header(lettre::message::header::ContentType::TEXT_PLAIN).body(body)?;
    let tls = || TlsParameters::new(mail.server.clone());
    let (port, tls) = match mail.security {
        MailSecurity::Starttls => (587, Tls::Required(tls()?)),
        MailSecurity::Tls => (465, Tls::Wrapper(tls()?)),
        MailSecurity::None => (25, Tls::None),
    };
    let mut smtp = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&mail.server)
        .port(mail.port.unwrap_or(port))
        .tls(tls)
        .timeout(Some(Duration::from_secs(30)));
    if let Some(user) = &mail.username {
        let password = expand_env(mail.password.as_deref().unwrap_or_default())?;
        smtp = smtp.credentials(Credentials::new(expand_env(user)?, password));
    }
    smtp.build().send(message).await.with_context(|| format!("sending mail through {}", mail.server))?;
    Ok(())
}

/// Send to one person instead of those who get the alerts.
pub async fn send_to(mail: &EmailConfig, to: &str, subject: &str, body: String) -> Result<()> {
    send(&EmailConfig { to: vec![to.into()], ..mail.clone() }, subject, body).await
}

/// Subject and text of the summary of all jobs over the last `days` days.
pub fn report(config: &Config, runs: &[JobRun], days: i64) -> (String, String) {
    let since = Utc::now() - Days::days(days);
    let recent: Vec<&JobRun> = runs.iter().filter(|r| r.started >= since).collect();
    let failed = recent.iter().filter(|r| r.status == Status::Failed).count();
    let findings = readiness::assess(config, runs, Utc::now());
    let problems = findings.iter().filter(|f| f.level == Level::Problem).count();
    let host = crate::repo::hostname();
    let others = crate::fleet::list(config).unwrap_or_default();
    let elsewhere = others.iter().filter(|c| ["silent", "failed"].contains(&c.state)).count();
    let subject = match (failed, problems) {
        (0, 0) if elsewhere > 0 => format!("Backup report for {host}: {elsewhere} other computer(s) need help"),
        (0, 0) => format!("Backup report for {host}: all good"),
        (0, n) => format!("Backup report for {host}: {n} problem(s) to fix"),
        (n, _) => format!("Backup report for {host}: {n} failed run(s)"),
    };
    let mut t = format!("The last {days} days on {host}\n\n");
    let mut late = 0;
    for name in config.jobs.keys() {
        let of_job: Vec<_> = recent.iter().filter(|r| r.job == *name).collect();
        let count = |s: Status| of_job.iter().filter(|r| r.status == s).count();
        let _ = writeln!(t, "{name}\n  {} runs: {} succeeded, {} with warnings, {} failed", of_job.len(), count(Status::Success), count(Status::Warning), count(Status::Failed));
        match runs.iter().rev().find(|r| r.job == *name && r.status != Status::Failed && r.snapshot.is_some()) {
            Some(r) => {
                let size = r.stats.as_ref().map(|s| format!(", {}", format_size(s.total_bytes, BINARY))).unwrap_or_default();
                let _ = writeln!(t, "  Newest backup: {}{size}", r.finished.with_timezone(&Local).format("%Y-%m-%d %H:%M"));
            }
            None => t.push_str("  No backup yet\n"),
        }
        if crate::late::is_late(name, &config.jobs[name], runs, Utc::now()) {
            let _ = writeln!(t, "  TOO OLD: a backup is expected every {} hours", config.jobs[name].max_age_hours.unwrap_or(0));
            late += 1;
        }
        if let Some(r) = of_job.last().filter(|r| r.status != Status::Success) {
            r.messages.iter().take(3).for_each(|m| { let _ = writeln!(t, "  Last message: {m}"); });
        }
        t.push('\n');
    }
    if !others.is_empty() {
        t.push_str("Other computers, the ones with problems first\n");
        for c in &others {
            let _ = writeln!(t, "  {:<8} {}, {}", c.state, c.name, c.summary());
            c.troubles().iter().for_each(|w| { let _ = writeln!(t, "           {w}"); });
        }
        t.push('\n');
    }
    t.push_str("Ready for an emergency?\n");
    for f in &findings {
        let mark = match f.level { Level::Ok => "ok     ", Level::Advice => "improve", Level::Problem => "PROBLEM" };
        let _ = writeln!(t, "  {mark}  {}", f.title);
    }
    let subject = if failed == 0 && late > 0 { format!("Backup report for {host}: {late} backup(s) too old") } else { subject };
    (subject, t)
}

pub async fn send_report(config: &Config) -> Result<()> {
    let mail = config.email.as_ref().context("there is no [email] section in the config")?;
    let runs = scheduler::read_history(config, usize::MAX)?;
    let (subject, text) = report(config, &runs, 7);
    send(mail, &subject, text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_services_get_their_own_format() {
        let mut run = JobRun::new(&Config::default(), "docs");
        run.status = Status::Failed;
        run.messages.push("disk full".into());
        let payload = |url: &str, run: &JobRun| payload(url, &title(run), &details(run), json!(run));
        let slack = payload("https://hooks.slack.com/services/x", &run);
        assert!(slack["text"].as_str().unwrap().contains("Backup of docs failed"), "{slack}");
        assert!(payload("https://discord.com/api/webhooks/1/x", &run)["content"].as_str().unwrap().contains("disk full"));
        assert_eq!(payload("https://x.webhook.office.com/y", &run)["type"], "message");
        assert_eq!(payload("https://notslack.com/hook", &run)["job"], "docs");
    }
}

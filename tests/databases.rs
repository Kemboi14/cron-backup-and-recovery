//! Database dumps with stand-in tools. scripts/test-databases.sh uses real servers.
#![cfg(unix)]

use cron_backup_recovery::config::Config;
use cron_backup_recovery::open_repo;
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::restore::{restore, RestoreOptions};
use cron_backup_recovery::scheduler::{run_job, JobProgress, JobRun, Status};
use cron_backup_recovery::storage::build_operator;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Run job "db" with the given `[[jobs.db.databases]]` content.
async fn run(dir: &Path, databases: &str) -> (Config, JobRun) {
    let d = dir.display();
    let file = dir.join("cbr.toml");
    std::fs::write(
        &file,
        format!(
            "[general]\nstate_dir = '{d}/state'\n[repositories.r]\nbackend = 'fs'\noptions = {{ root = '{d}/repo' }}\n\
             [jobs.db]\nrepository = 'r'\n{databases}"
        ),
    )
    .unwrap();
    let config = Config::load(&file).unwrap();
    if !dir.join("repo/config.json").exists() && !dir.join("repo").exists() {
        let op = build_operator(&config.repository("r").unwrap()).unwrap();
        Repo::init("r", op, None, 2).await.unwrap();
    }
    let run = run_job(&config, "db", &JobProgress::default()).await.unwrap();
    (config, run)
}

fn tool(dir: &Path, name: &str, script: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

async fn restored(config: &Config, run: &JobRun, target: &Path) {
    let repo = open_repo(config, "r", false).await.unwrap();
    let opts = RestoreOptions { target: target.into(), ..Default::default() };
    let st = restore(&repo, run.snapshot.as_ref().unwrap(), &opts).await.unwrap();
    assert_eq!(st.errors, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn hana_files_are_stored_and_removed_from_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let staging = tmp.path().join("staging");
    std::fs::create_dir(&staging).unwrap();
    std::fs::write(staging.join("other"), "not ours").unwrap();
    // Writes the files HANA would write for the prefix in the statement.
    let hdbsql = tool(
        tmp.path(),
        "hdbsql",
        r#"for a; do last=$a; done
           p=$(echo "$last" | sed "s/.*('\(.*\)').*/\1/")
           echo topology > "${p}_databackup_0_1"; echo data > "${p}_databackup_2_1""#,
    );
    let db = format!(
        "[[jobs.db.databases]]\ntype = 'hana'\ndatabase = 'HDB'\nuser_key = 'BACKUP'\nstaging_dir = '{}'\nprogram = '{hdbsql}'\n",
        staging.display()
    );
    let (config, run) = run(tmp.path(), &db).await;
    assert_eq!(run.status, Status::Success, "{:?}", run.messages);
    assert_eq!(run.stats.as_ref().unwrap().files, 2);
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 1, "only the unrelated file stays");

    let out = tmp.path().join("out");
    restored(&config, &run, &out).await;
    let mut names: Vec<String> = std::fs::read_dir(out.join("databases/hana/HDB"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert!(names[0].starts_with("cbr_") && names[0].ends_with("_databackup_0_1"), "{names:?}");
    assert!(names[1].ends_with("_databackup_2_1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_dumps_never_become_snapshots() {
    let tmp = tempfile::tempdir().unwrap();
    let staging = tmp.path().join("staging");
    std::fs::create_dir(&staging).unwrap();
    // A HANA error with exit code 0, after part of the backup was written.
    let hdbsql = tool(
        tmp.path(),
        "hdbsql",
        r#"for a; do last=$a; done
           p=$(echo "$last" | sed "s/.*('\(.*\)').*/\1/")
           echo part > "${p}_databackup_0_1"; echo "* 447: backup could not be completed SQLSTATE: HY000" >&2"#,
    );
    let hana = format!("type = 'hana'\nuser_key = 'K'\nstaging_dir = '{}'\nprogram = '{hdbsql}'\n", staging.display());
    for (db, message) in [
        (hana.as_str(), "447: backup could not be completed"),
        ("type = 'command'\nname = 'x'\ncommand = 'echo half; echo broken >&2; exit 1'\n", "broken"),
        ("type = 'command'\nname = 'x'\ncommand = 'true'\n", "the dump is empty"),
        ("type = 'postgresql'\nprogram = '/does/not/exist'\n", "is it installed?"),
    ] {
        let (config, run) = run(tmp.path(), &format!("[[jobs.db.databases]]\n{db}")).await;
        assert_eq!(run.status, Status::Failed, "{db}");
        assert!(run.messages.join("\n").contains(message), "{:?}", run.messages);
        let repo = open_repo(&config, "r", false).await.unwrap();
        assert!(repo.list_snapshots().await.unwrap().is_empty());
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0, "staging must be cleaned");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn command_output_is_streamed_next_to_files() {
    let tmp = tempfile::tempdir().unwrap();
    let docs = tmp.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), "hello").unwrap();
    let db = format!(
        "sources = ['{}']\n[[jobs.db.databases]]\ntype = 'command'\nname = 'numbers.txt'\ncommand = 'seq 1 300000'\n",
        docs.display()
    );
    let (config, run) = run(tmp.path(), &db).await;
    assert_eq!(run.status, Status::Success, "{:?}", run.messages);
    let out = tmp.path().join("out");
    restored(&config, &run, &out).await;
    let text = std::fs::read_to_string(out.join("databases/command/numbers.txt")).unwrap();
    assert!(text.starts_with("1\n2\n") && text.ends_with("300000\n"));
}

#[test]
fn bad_settings_are_refused() {
    let load = |db: &str| {
        let text = format!("[repositories.r]\nbackend = 'memory'\n[jobs.j]\nrepository = 'r'\n{db}");
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.validate()
    };
    assert!(load("").is_err(), "nothing to back up");
    assert!(load("[[jobs.j.databases]]\ntype = 'hana'\n").is_err());
    let pg = "[[jobs.j.databases]]\ntype = 'postgres'\n";
    assert!(load(pg).is_ok());
    assert!(load(&format!("{pg}{pg}")).is_err(), "same name twice");
}

//! Recovery from damage, interrupted work and suspicious sources.

use cron_backup_recovery::backup::{backup, BackupOptions};
use cron_backup_recovery::config::{Config, JobConfig, RepoConfig, Retention};
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::restore::{restore, RestoreOptions};
use cron_backup_recovery::scheduler::{run_job, JobProgress, Status};
use cron_backup_recovery::{copy, maintenance, storage};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn repo_config(root: &Path) -> RepoConfig {
    RepoConfig {
        backend: "fs".into(),
        options: BTreeMap::from([("root".to_string(), root.display().to_string())]),
        ..Default::default()
    }
}

async fn init(root: &Path) -> Repo {
    let op = storage::build_operator(&repo_config(root)).unwrap();
    Repo::init("r", op, None, 4).await.unwrap()
}

fn job(src: &Path) -> BackupOptions {
    BackupOptions { job: "j".into(), sources: vec![src.to_path_buf()], ..Default::default() }
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn repair_lets_the_next_backup_heal_old_snapshots() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, root) = (tmp.path().join("src"), tmp.path().join("repo"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), "important").unwrap();
    let repo = init(&root).await;
    let first = backup(&repo, &job(&src)).await.unwrap();

    let chunk = files_below(&root.join("data")).remove(0);
    std::fs::write(&chunk, b"").unwrap(); // what a crash could leave behind
    let report = maintenance::check(&repo, true).await.unwrap();
    assert_eq!((report.damaged.len(), report.removed_chunks), (1, 0));
    assert!(chunk.exists(), "a plain check changes nothing");

    let report = maintenance::check_with(&repo, true, true).await.unwrap();
    assert_eq!(report.removed_chunks, 1);
    backup(&repo, &job(&src)).await.unwrap();
    assert!(maintenance::check(&repo, true).await.unwrap().ok());

    let target = tmp.path().join("out");
    let opts = RestoreOptions { target: target.clone(), ..Default::default() };
    restore(&repo, &first.id, &opts).await.unwrap();
    assert_eq!(std::fs::read(&files_below(&target)[0]).unwrap(), b"important");
}

#[tokio::test(flavor = "multi_thread")]
async fn copy_replaces_chunks_the_destination_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, dst_root) = (tmp.path().join("src"), tmp.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), "important").unwrap();
    let (repo, dst) = (init(&tmp.path().join("repo")).await, init(&dst_root).await);
    backup(&repo, &job(&src)).await.unwrap();
    copy::copy(&repo, &dst, None).await.unwrap();
    std::fs::remove_file(&files_below(&dst_root.join("data"))[0]).unwrap();
    backup(&repo, &job(&src)).await.unwrap();
    copy::copy(&repo, &dst, None).await.unwrap();
    assert!(maintenance::check(&dst, true).await.unwrap().ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn check_reports_broken_snapshots_and_prune_cleans_leftovers() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, root) = (tmp.path().join("src"), tmp.path().join("repo"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), "x").unwrap();
    let repo = init(&root).await;
    let good = backup(&repo, &job(&src)).await.unwrap();
    std::fs::write(root.join("trees/orphan"), "x").unwrap();
    std::fs::write(root.join(".tmp/half-written"), "x").unwrap();
    maintenance::prune(&repo, false).await.unwrap();
    assert!(!root.join("trees/orphan").exists());
    assert!(!root.join(".tmp/half-written").exists());
    assert!(maintenance::check(&repo, true).await.unwrap().ok());

    std::fs::write(root.join("snapshots/broken"), "x").unwrap();
    let report = maintenance::check(&repo, false).await.unwrap();
    assert_eq!(report.broken_snapshots, ["broken"]);
    assert_eq!(repo.find_snapshot("latest", None).await.unwrap().id, good.id);
    assert!(maintenance::prune(&repo, false).await.is_err(), "unknown references: delete nothing");
    maintenance::forget_ids(&repo, &["broken".into()]).await.unwrap();
    maintenance::prune(&repo, false).await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn notices_edits_that_keep_size_and_mtime() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let file = src.join("a");
    std::fs::write(&file, "one").unwrap();
    let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
    let repo = init(&tmp.path().join("repo")).await;
    backup(&repo, &job(&src)).await.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&file, "two").unwrap();
    std::fs::File::options().write(true).open(&file).unwrap().set_modified(mtime).unwrap();
    let second = backup(&repo, &job(&src)).await.unwrap();
    assert_eq!((second.stats.unchanged_files, second.stats.new_chunks), (0, 1));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn restore_never_writes_through_a_planted_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (src, target) = (tmp.path().join("src"), tmp.path().join("out"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), "data").unwrap();
    std::fs::set_permissions(src.join("a"), std::fs::Permissions::from_mode(0o640)).unwrap();
    let repo = init(&tmp.path().join("repo")).await;
    let snap = backup(&repo, &job(&src)).await.unwrap();

    let src = std::fs::canonicalize(&src).unwrap();
    let dir = target.join(src.strip_prefix("/").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let victim = tmp.path().join("victim");
    std::fs::write(&victim, "untouched").unwrap();
    std::os::unix::fs::symlink(&victim, dir.join(".a.cbr-partial")).unwrap();
    let opts = RestoreOptions { target, overwrite: true, ..Default::default() };
    assert_eq!(restore(&repo, &snap.id, &opts).await.unwrap().errors, 0);
    assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
    assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"data");

    // a second restore repairs permissions of files with unchanged content
    std::fs::set_permissions(dir.join("a"), std::fs::Permissions::from_mode(0o666)).unwrap();
    restore(&repo, &snap.id, &opts).await.unwrap();
    assert_eq!(std::fs::metadata(dir.join("a")).unwrap().permissions().mode() & 0o777, 0o640);
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_source_does_not_rotate_good_snapshots_out() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, root) = (tmp.path().join("src"), tmp.path().join("repo"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), "x").unwrap();
    let repo = init(&root).await;
    let mut config = Config::default();
    config.general.state_dir = tmp.path().join("state");
    config.repositories.insert("r".into(), repo_config(&root));
    config.jobs.insert(
        "j".into(),
        JobConfig {
            repository: "r".into(),
            sources: vec![src.clone()],
            retention: Some(Retention { keep_last: Some(1), ..Default::default() }),
            ..Default::default()
        },
    );
    let run = || async { run_job(&config, "j", &JobProgress::default()).await.unwrap() };
    assert_eq!(run().await.status, Status::Success);
    std::fs::remove_file(src.join("a")).unwrap(); // like an unmounted disk
    for _ in 0..2 {
        let r = run().await;
        assert_eq!((r.status, r.forgotten_snapshots), (Status::Warning, 0));
    }
    std::fs::write(src.join("a"), "x").unwrap();
    let r = run().await;
    assert_eq!((r.status, r.forgotten_snapshots), (Status::Success, 3));
    assert_eq!(repo.list_snapshots().await.unwrap().len(), 1);
}

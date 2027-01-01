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

    let report = maintenance::check_with(&repo, 100, true).await.unwrap();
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
async fn a_damaged_snapshot_does_not_hold_up_copies_of_others() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, root) = (tmp.path().join("src"), tmp.path().join("repo"));
    std::fs::create_dir(&src).unwrap();
    let (repo, dst) = (init(&root).await, init(&tmp.path().join("dst")).await);
    let mut ids = Vec::new();
    for content in ["lost chunk", "lost listing", "fine"] {
        std::fs::write(src.join("a"), content).unwrap();
        std::fs::write(src.join("b"), "in all of them").unwrap();
        ids.push(backup(&repo, &job(&src)).await.unwrap().id);
    }
    let first = repo.load_tree(&ids[0]).await.unwrap();
    let chunk = &first.nodes.iter().find(|n| n.path.ends_with("/a")).unwrap().chunks[0];
    std::fs::remove_file(root.join("data").join(&chunk[..2]).join(chunk)).unwrap();
    std::fs::write(root.join("trees").join(&ids[1]), "rot").unwrap();

    let report = maintenance::check(&repo, false).await.unwrap();
    assert_eq!(report.missing, [(ids[0][..8].to_string(), chunk.clone())]);
    let copied = copy::copy(&repo, &dst, None).await.unwrap();
    assert_eq!((copied.snapshots.as_slice(), copied.damaged.as_slice()), (&ids[2..], &ids[..2]));
    assert!(copied.problem("r").unwrap().contains(&ids[0][..8]));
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

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn unusual_names_and_attributes_survive() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = std::fs::canonicalize(tmp.path()).unwrap().join("src");
    std::fs::create_dir(&src).unwrap();
    // Two names that look the same once their invalid bytes are replaced, and a backslash.
    #[cfg(not(target_os = "macos"))]
    let names = [&b"caf\xe9"[..], b"caf\xe8", b"back\\slash"].map(OsStr::from_bytes);
    // Disks of Macs refuse such names.
    #[cfg(target_os = "macos")]
    let names = ["café", "cafè", "back\\slash"].map(|n| OsStr::from_bytes(n.as_bytes()));
    for (i, name) in names.iter().enumerate() {
        std::fs::write(src.join(name), format!("content {i}")).unwrap();
    }
    std::os::unix::fs::symlink(names[0], src.join("link")).unwrap();
    let has_xattrs = xattr::set(src.join(names[0]), "user.note", b"kept").is_ok();
    std::fs::set_permissions(src.join(names[0]), std::os::unix::fs::PermissionsExt::from_mode(0o400)).unwrap();

    let repo = init(&tmp.path().join("repo")).await;
    let first = backup(&repo, &job(&src)).await.unwrap();
    assert_eq!((first.stats.files, first.stats.errors), (3, 0));
    let again = backup(&repo, &job(&src)).await.unwrap();
    assert_eq!(again.stats.unchanged_files, 3);

    let target = tmp.path().join("out");
    let opts = RestoreOptions { target: target.clone(), ..Default::default() };
    let st = restore(&repo, &again.id, &opts).await.unwrap();
    assert_eq!((st.files, st.errors, st.attributes_failed), (3, 0, 0));
    let out = target.join(src.strip_prefix("/").unwrap());
    for (i, name) in names.iter().enumerate() {
        assert_eq!(std::fs::read_to_string(out.join(name)).unwrap(), format!("content {i}"));
    }
    assert_eq!(std::fs::read_link(out.join("link")).unwrap().as_os_str(), names[0]);
    if has_xattrs {
        assert_eq!(xattr::get(out.join(names[0]), "user.note").unwrap().unwrap(), b"kept");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_check_finds_damage() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, root) = (tmp.path().join("src"), tmp.path().join("repo"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), "x").unwrap();
    let repo = init(&root).await;
    backup(&repo, &job(&src)).await.unwrap();
    let mut config = Config::default();
    config.general.state_dir = tmp.path().join("state");
    // a small share still verifies at least one chunk
    let rc = RepoConfig { check_data_percent: Some(1), ..repo_config(&root) };
    config.repositories.insert("r".into(), rc);
    let check = || async { run_job(&config, "check:r", &JobProgress::default()).await.unwrap() };
    let good = check().await;
    assert_eq!(good.status, Status::Success, "{:?}", good.messages);
    assert!(good.messages[0].contains("1 chunks downloaded"), "{:?}", good.messages);
    std::fs::write(&files_below(&root.join("data"))[0], b"rot").unwrap();
    let bad = check().await;
    assert_eq!(bad.status, Status::Failed);
    assert!(bad.messages[0].contains("1 damaged"), "{:?}", bad.messages);
    assert!(repo.list_locks().await.unwrap().is_empty());
}

/// The dashboard writes special characters of picked files like this, as `\` is no escape on Windows.
#[test]
fn bracketed_patterns_match_literally() {
    let set = cron_backup_recovery::backup::build_globset(&["C/a [[]1[]][*][{]x[}].txt".into()]).unwrap();
    assert!(set.is_match("C/a [1]*{x}.txt"));
    assert!(!set.is_match("C/a 1bx.txt"));
}

use cron_backup_recovery::backup::{backup, repo_path, BackupOptions};
use cron_backup_recovery::config::{RepoConfig, Retention};
use cron_backup_recovery::repo::Repo;
use cron_backup_recovery::restore::{restore, RestoreOptions};
use cron_backup_recovery::{copy, maintenance, storage};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fs_op(root: &Path) -> opendal::Operator {
    let mut options = BTreeMap::new();
    options.insert("root".to_string(), root.display().to_string());
    storage::build_operator(&RepoConfig {
        backend: "local".into(),
        options,
        ..Default::default()
    })
    .unwrap()
}

/// Deterministic pseudo-random bytes (xorshift), incompressible like real media.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn write(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// Assert that every file under `src` exists with the same bytes under `restored`.
fn assert_same_tree(src: &Path, restored_root: &Path) {
    for entry in walkdir::WalkDir::new(src) {
        let entry = entry.unwrap();
        let rel = repo_path(entry.path()).0;
        let dest = restored_root.join(rel);
        let ft = entry.file_type();
        if ft.is_file() {
            assert_eq!(
                std::fs::read(entry.path()).unwrap(),
                std::fs::read(&dest).unwrap_or_else(|_| panic!("missing {}", dest.display())),
                "content differs: {}",
                dest.display()
            );
        } else if ft.is_symlink() {
            assert_eq!(
                std::fs::read_link(entry.path()).unwrap(),
                std::fs::read_link(&dest).unwrap()
            );
        } else if ft.is_dir() {
            assert!(dest.is_dir(), "missing dir {}", dest.display());
        }
    }
}

fn opts(job: &str, src: &Path) -> BackupOptions {
    BackupOptions {
        job: job.into(),
        sources: vec![src.to_path_buf()],
        exclude: vec!["*.tmp".into()],
        ..Default::default()
    }
}

/// Files with several names stay one file, and get SELinux labels where there are any.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn hard_links_stay_linked() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = std::fs::canonicalize(tmp.path()).unwrap().join("src");
    write(&src.join("a/one"), &noise(50_000, 7));
    std::fs::create_dir_all(src.join("b")).unwrap();
    std::fs::hard_link(src.join("a/one"), src.join("b/two")).unwrap();
    std::fs::hard_link(src.join("a/one"), src.join("three")).unwrap();
    write(&src.join("alone"), b"x");
    let repo = Repo::init("r", fs_op(&tmp.path().join("repo")), None, 4).await.unwrap();
    let snap = backup(&repo, &opts("j", &src)).await.unwrap();
    let out = tmp.path().join("out");
    let o = RestoreOptions { target: out.clone(), overwrite: true, ..Default::default() };
    let base = out.join(repo_path(&src).0);
    let id = |p: &str| std::fs::metadata(base.join(p)).unwrap().ino();
    // The second time over what is there, the third with one name that was replaced.
    for round in 0..3 {
        if round == 2 {
            std::fs::remove_file(base.join("three")).unwrap();
            write(&base.join("three"), b"something else");
        }
        restore(&repo, &snap.id, &o).await.unwrap();
        assert_same_tree(&src, &out);
        assert_eq!((id("a/one"), id("a/one")), (id("b/two"), id("three")), "round {round}");
        assert_ne!(id("alone"), id("three"));
        assert_eq!(std::fs::metadata(base.join("three")).unwrap().nlink(), 3);
        assert_eq!(walkdir::WalkDir::new(&base).into_iter().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("cbr-partial")).count(), 0);
    }
    // What is there may stay: then nothing may be linked to a file with other content.
    write(&base.join("a/one"), b"mine");
    std::fs::remove_file(base.join("b/two")).unwrap();
    restore(&repo, &snap.id, &RestoreOptions { overwrite: false, ..o }).await.unwrap();
    assert_eq!(std::fs::read(base.join("a/one")).unwrap(), b"mine");
    assert_eq!(std::fs::read(base.join("b/two")).unwrap(), noise(50_000, 7));
}

/// What is mounted from elsewhere is left out, but its folder is there after a restore.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn only_disks_of_this_computer() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repo::init("r", fs_op(&tmp.path().join("repo")), None, 4).await.unwrap();
    // The kernel has other file systems below this one.
    let snap = backup(&repo, &BackupOptions { local_only: true, ..opts("j", Path::new("/dev")) }).await.unwrap();
    let tree = repo.load_tree(&snap.id).await.unwrap();
    let shm: Vec<_> = tree.nodes.iter().filter(|n| n.path.starts_with("dev/shm")).collect();
    assert_eq!(shm.len(), 1);
    assert_eq!((shm[0].path.as_str(), shm[0].mode), ("dev/shm", 0o1777));
    assert!(!tree.nodes.iter().any(|n| n.path.starts_with("dev/pts/")));

    // Whoever names it as a source too gets its files and its real metadata.
    let both = BackupOptions { local_only: true, sources: vec!["/dev".into(), "/dev/shm".into()], ..opts("both", Path::new("/dev")) };
    let tree = repo.load_tree(&backup(&repo, &both).await.unwrap().id).await.unwrap();
    assert!(!tree.nodes.iter().find(|n| n.path == "dev/shm").unwrap().placeholder);

    use std::os::unix::fs::PermissionsExt;
    // The folder is made once. Later a share may be mounted there, which a restore must not change.
    let out = tmp.path().join("out");
    let o = RestoreOptions { target: out.clone(), include: vec!["dev/shm".into()], overwrite: true, ..Default::default() };
    let place = out.join("dev/shm");
    let mode = || std::fs::metadata(&place).unwrap().permissions().mode() & 0o7777;
    restore(&repo, &snap.id, &o).await.unwrap();
    assert_eq!(mode(), 0o1777);
    std::fs::set_permissions(&place, std::fs::Permissions::from_mode(0o750)).unwrap();
    let time = std::fs::metadata(&place).unwrap().modified().unwrap();
    assert_eq!(restore(&repo, &snap.id, &o).await.unwrap().errors, 0);
    assert_eq!((mode(), std::fs::metadata(&place).unwrap().modified().unwrap()), (0o750, time));
}

#[tokio::test(flavor = "multi_thread")]
async fn full_lifecycle() {
    let tmp = tempfile::tempdir().unwrap();
    let src: PathBuf = std::fs::canonicalize(tmp.path()).unwrap().join("src");
    write(&src.join("docs/readme.txt"), b"hello world\n");
    write(&src.join("docs/empty.txt"), b"");
    write(&src.join("media/big.bin"), &noise(6 * 1024 * 1024, 7));
    write(&src.join("media/text.log"), &b"log line repeated\n".repeat(50_000));
    write(&src.join("cache/skip.tmp"), b"should be excluded");
    #[cfg(unix)]
    std::os::unix::fs::symlink("docs/readme.txt", src.join("link")).unwrap();

    // --- init + first (full) backup -------------------------------------------
    let repo_dir = tmp.path().join("repo");
    let repo = Repo::init("main", fs_op(&repo_dir), Some("s3cret"), 4).await.unwrap();
    assert!(Repo::init("main", fs_op(&repo_dir), Some("x"), 4).await.is_err());

    let s1 = backup(&repo, &opts("files", &src)).await.unwrap();
    assert_eq!(s1.stats.files, 4, "excluded *.tmp must not be counted");
    assert_eq!(s1.stats.errors, 0);
    assert!(s1.stats.new_chunks >= 5);
    assert!(s1.parent.is_none());
    // ownership is recorded
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let me = std::fs::metadata(&src).unwrap();
        let tree = repo.load_tree(&s1.id).await.unwrap();
        assert!(tree.nodes.iter().all(|n| n.uid == Some(me.uid()) && n.gid == Some(me.gid())));
    }
    // the repetitive log compresses well
    assert!(s1.stats.stored_bytes < s1.stats.new_bytes);

    // --- wrong password ----------------------------------------------------------
    assert!(Repo::open("main", fs_op(&repo_dir), Some("nope"), 4).await.is_err());
    let repo = Repo::open("main", fs_op(&repo_dir), Some("s3cret"), 4).await.unwrap();

    // --- incremental backup ------------------------------------------------------
    let v1_big = std::fs::read(src.join("media/big.bin")).unwrap();
    let v1_dir = tmp.path().join("v1-copy");
    copy_dir(&src, &v1_dir);
    let mut big = v1_big.clone();
    big.extend_from_slice(&noise(100_000, 99));
    write(&src.join("media/big.bin"), &big);
    write(&src.join("docs/new.txt"), b"brand new");
    std::fs::remove_file(src.join("docs/empty.txt")).unwrap();

    let s2 = backup(&repo, &opts("files", &src)).await.unwrap();
    assert_eq!(s2.parent.as_deref(), Some(s1.id.as_str()));
    assert_eq!(s2.stats.unchanged_files, 2, "readme + log reused from parent");
    assert!(
        s2.stats.new_bytes < 3 * 1024 * 1024,
        "only changed chunks of big.bin are uploaded, got {}",
        s2.stats.new_bytes
    );

    // --- dedup across jobs ---------------------------------------------------------
    let s3 = backup(&repo, &opts("other-job", &src)).await.unwrap();
    assert_eq!(s3.stats.new_chunks, 0, "identical data must be fully deduplicated");

    // --- restore old snapshot ------------------------------------------------------
    let out1 = tmp.path().join("restore1");
    let st = restore(&repo, &s1.id, &RestoreOptions { target: out1.clone(), overwrite: true, ..Default::default() })
        .await
        .unwrap();
    assert_eq!(st.errors, 0);
    let restored_src = out1.join(repo_path(&src).0);
    assert!(std::fs::read(restored_src.join("media/big.bin")).unwrap() == v1_big, "big.bin differs");
    assert!(restored_src.join("docs/empty.txt").exists());
    assert!(!restored_src.join("cache/skip.tmp").exists());
    assert_same_tree_rel(&v1_dir, &restored_src);

    // restoring again skips unchanged files
    let again = restore(&repo, &s1.id, &RestoreOptions { target: out1.clone(), overwrite: true, ..Default::default() })
        .await
        .unwrap();
    assert_eq!(again.files, 0);
    assert_eq!(again.skipped, 4);

    // --- partial restore of the latest snapshot -----------------------------------
    let out2 = tmp.path().join("restore2");
    let include = format!("{}/docs", repo_path(&src).0);
    let st = restore(&repo, &s2.id, &RestoreOptions { target: out2.clone(), include: vec![include], overwrite: true, ..Default::default() })
        .await
        .unwrap();
    assert_eq!(st.files, 2);
    let r2 = out2.join(repo_path(&src).0);
    assert_eq!(std::fs::read(r2.join("docs/new.txt")).unwrap(), b"brand new");
    assert!(!r2.join("media").exists());

    // --- retention + prune ----------------------------------------------------------
    let keep1 = Retention { keep_last: Some(1), ..Default::default() };
    let decisions = maintenance::forget(&repo, &keep1, Some("files"), false).await.unwrap();
    assert_eq!(decisions.iter().filter(|d| !d.keep).count(), 1);
    let report = maintenance::prune(&repo, false).await.unwrap();
    assert!(report.removed_chunks >= 1, "old big.bin chunks are garbage now");
    let check = maintenance::check(&repo, true).await.unwrap();
    assert!(check.ok(), "{check:?}");
    assert_eq!(check.snapshots, 2);

    // the surviving snapshot still restores completely
    let out3 = tmp.path().join("restore3");
    restore(&repo, &s2.id, &RestoreOptions { target: out3.clone(), overwrite: true, ..Default::default() })
        .await
        .unwrap();
    std::fs::remove_dir_all(src.join("cache")).unwrap(); // excluded from the backup
    assert_same_tree(&src, &out3);

    // --- backup copy to an unencrypted second repository ---------------------------
    let off_dir = tmp.path().join("offsite");
    let offsite = Repo::init("offsite", fs_op(&off_dir), None, 4).await.unwrap();
    let copied = copy::copy(&repo, &offsite, Some("files")).await.unwrap();
    assert_eq!(copied.snapshots, vec![s2.id.clone()]);
    assert!(copy::copy(&repo, &offsite, Some("files")).await.unwrap().snapshots.is_empty(), "copy is incremental");
    assert!(maintenance::check(&offsite, true).await.unwrap().ok());
    let out4 = tmp.path().join("restore4");
    restore(&offsite, &s2.id, &RestoreOptions { target: out4.clone(), overwrite: true, ..Default::default() })
        .await
        .unwrap();
    let r4 = out4.join(repo_path(&src).0);
    assert_eq!(std::fs::read(r4.join("media/big.bin")).unwrap(), big);

    // --- corruption is detected ------------------------------------------------------
    let chunk_file = walkdir::WalkDir::new(repo_dir.join("data"))
        .into_iter()
        .filter_map(Result::ok)
        .find(|e| e.file_type().is_file())
        .unwrap();
    let mut bytes = std::fs::read(chunk_file.path()).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x55;
    std::fs::write(chunk_file.path(), bytes).unwrap();
    let check = maintenance::check(&repo, true).await.unwrap();
    assert_eq!(check.damaged.len(), 1);
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry.unwrap();
        let dest = to.join(entry.path().strip_prefix(from).unwrap());
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&dest).unwrap();
        } else if entry.file_type().is_file() {
            std::fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// Compare a plain copy (relative layout) with a restored directory, ignoring *.tmp.
fn assert_same_tree_rel(copy: &Path, restored: &Path) {
    for entry in walkdir::WalkDir::new(copy) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() || entry.path().extension().is_some_and(|e| e == "tmp") {
            continue;
        }
        let rel = entry.path().strip_prefix(copy).unwrap();
        assert_eq!(
            std::fs::read(entry.path()).unwrap(),
            std::fs::read(restored.join(rel)).unwrap(),
            "{}",
            rel.display()
        );
    }
}

#[tokio::test]
async fn ransomware_is_noticed() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let repo = Repo::init("r", fs_op(&tmp.path().join("repo")), Some("pw"), 4).await.unwrap();
    let o = BackupOptions { watch: true, exclude: vec![], ..opts("j", &src) };
    for i in 0..40 {
        write(&src.join(format!("a/{i}.docx")), format!("text number {i} ").repeat(200).as_bytes());
        write(&src.join(format!("vault/{i}.bin")), &noise(3000, i + 1));
    }
    assert_eq!(backup(&repo, &o).await.unwrap().alarm, None);

    // Always unreadable: no reason to worry when they change.
    for i in 0..40 {
        write(&src.join(format!("vault/{i}.bin")), &noise(3000, i + 1000));
    }
    write(&src.join("a/1.docx"), b"changed");
    assert_eq!(backup(&repo, &o).await.unwrap().alarm, None);

    for i in 0..30 {
        std::fs::remove_file(src.join(format!("a/{i}.docx"))).unwrap();
        write(&src.join(format!("a/{i}.docx.locked")), &noise(3000, i + 5000));
    }
    let snap = backup(&repo, &o).await.unwrap();
    let alarm = snap.alarm.clone().unwrap();
    assert!(alarm.contains("of 80 files were replaced"), "{alarm}");

    // Later backups look normal, but nothing from before is deleted until someone says so.
    assert_eq!(backup(&repo, &o).await.unwrap().alarm, None);
    let policy = Retention { keep_last: Some(1), ..Default::default() };
    maintenance::forget(&repo, &policy, None, false).await.unwrap();
    assert_eq!(repo.list_snapshots().await.unwrap().len(), 4);
    assert!(repo.clear_alarm(&snap).await.unwrap());
    maintenance::forget(&repo, &policy, None, false).await.unwrap();
    assert_eq!(repo.list_snapshots().await.unwrap().len(), 1);
}

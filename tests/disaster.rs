//! Emergencies, played through with the real program: a lost computer, a lost key file,
//! damaged backups, and database dumps that end too early.

use cron_backup_recovery::database::{inspect, DatabaseConfig, DumpState, Kind};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PASSWORD: &str = "it's a $ecret \"pässword\"";

/// A computer: its own files, settings and history. The repository is somewhere else.
struct Computer {
    dir: PathBuf,
    program: PathBuf,
    config: PathBuf,
    password: Option<&'static str>,
}

impl Computer {
    fn cbr(&self, args: &[&str]) -> Output {
        let mut c = Command::new(&self.program);
        c.arg("-c").arg(&self.config).args(args).current_dir(&self.dir).env_remove("CBR_PASSWORD").env_remove("REPO_PW");
        c.env("CBR_STATE_DIR", self.dir.join("state"));
        c.envs(self.password.map(|p| ("REPO_PW", p)));
        c.output().unwrap()
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.cbr(args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{args:?}: {text}{}", String::from_utf8_lossy(&out.stderr));
        text
    }

    #[track_caller]
    fn fails(&self, args: &[&str]) -> String {
        let out = self.cbr(args);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success(), "{args:?} should fail: {text}");
        text
    }
}

/// `CBR_TEST_PROGRAM` is for tests that were built on another system than they run on.
fn program() -> PathBuf {
    std::env::var_os("CBR_TEST_PROGRAM").unwrap_or_else(|| env!("CARGO_BIN_EXE_cbr").into()).into()
}

fn office(root: &Path, extra: &str) -> Computer {
    let dir = root.join("office");
    let data = dir.join("data");
    std::fs::create_dir_all(data.join("invoices/2026")).unwrap();
    std::fs::write(data.join("invoices/2026/one.txt"), "first invoice").unwrap();
    std::fs::write(data.join("empty"), "").unwrap();
    std::fs::write(data.join("photo.bin"), (0..3_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect::<Vec<_>>()).unwrap();
    let config = dir.join("cbr.toml");
    std::fs::write(
        &config,
        format!(
            "[repositories.nas]\nbackend = \"fs\"\npassword_env = \"REPO_PW\"\noptions = {{ root = '{}' }}\n\
             [jobs.office]\nrepository = \"nas\"\nsources = ['{}']\n{extra}\n",
            root.join("nas").display(),
            data.display()
        ),
    )
    .unwrap();
    let pc = Computer { dir, program: program(), config, password: Some(PASSWORD) };
    pc.ok(&["init", "-r", "nas"]);
    pc.ok(&["run", "office"]);
    pc
}

fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out: Vec<_> = walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().is_file())
        .map(|e| (e.path().strip_prefix(dir).unwrap().to_path_buf(), std::fs::read(e.path()).unwrap()))
        .collect();
    out.sort();
    out
}

fn temp() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = if cfg!(windows) { tmp.path().into() } else { std::fs::canonicalize(tmp.path()).unwrap() };
    (tmp, root)
}

#[test]
fn recover_on_a_new_computer_with_only_the_kit() {
    let (_tmp, root) = temp();
    let pc = office(&root, "");
    let before = files(&pc.dir.join("data"));
    assert_eq!(before.len(), 3);

    let plain = root.join("kit-plain");
    pc.ok(&["recovery-kit", "-o", plain.to_str().unwrap()]);
    for (path, content) in files(&plain).into_iter().filter(|(p, _)| p.extension().is_some_and(|e| e != "exe")) {
        assert!(!String::from_utf8_lossy(&content).contains("a $ecret"), "{} has the password", path.display());
    }
    assert!(std::fs::read_to_string(plain.join("RECOVERY.txt")).unwrap().contains("REPO_PW"));
    let kit = root.join("kit");
    pc.ok(&["recovery-kit", "--with-passwords", "-o", kit.to_str().unwrap()]);
    pc.fails(&["recovery-kit", "-o", kit.to_str().unwrap()]); // never overwrites one
    #[cfg(unix)]
    for f in ["", "RECOVERY.txt", "PASSWORDS.sh", "cbr.toml", "keys"] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(kit.join(f)).unwrap().permissions().mode() & 0o077, 0, "{f}");
    }

    // The computer burns down, and someone deleted the key file of the repository.
    let data = pc.dir.join("data");
    std::fs::remove_dir_all(&pc.dir).unwrap();
    std::fs::remove_file(root.join("nas/config")).unwrap();

    let new = Computer {
        dir: kit.clone(),
        program: kit.join(if cfg!(windows) { "cbr.exe" } else { "cbr" }),
        config: kit.join("cbr.toml"),
        password: Some("wrong"),
    };
    assert!(new.fails(&["snapshots", "-r", "nas"]).contains("no repository found"));
    let key = kit.join("keys/nas.json");
    assert!(new.fails(&["restore-key", "-r", "nas", key.to_str().unwrap()]).contains("wrong password"));
    assert!(!root.join("nas/config").exists());

    // The passwords come back exactly, whatever characters they have.
    #[cfg(unix)]
    {
        let out = Command::new("sh").args(["-c", ". ./PASSWORDS.sh; printf %s \"$REPO_PW\""]).current_dir(&kit).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), PASSWORD);
    }
    #[cfg(windows)]
    {
        let script = "Set-ExecutionPolicy -Scope Process Bypass -Force; . .\\PASSWORDS.ps1; exit [int]($env:REPO_PW -cne $env:EXPECTED)";
        let status = Command::new("powershell").args(["-NoProfile", "-Command", script]).env("EXPECTED", PASSWORD).current_dir(&kit).status().unwrap();
        assert!(status.success());
    }
    let new = Computer { password: Some(PASSWORD), ..new };
    new.ok(&["restore-key", "-r", "nas", key.to_str().unwrap()]);
    assert!(new.fails(&["restore-key", "-r", "nas", key.to_str().unwrap()]).contains("nothing was changed"));
    new.ok(&["restore", "-r", "nas", "latest", "--job", "office", "--target", "/", "--verify"]);
    assert_eq!(files(&data), before);
}

/// Two computers with the same job name in one repository must not get each other's files.
#[test]
fn another_computer_is_never_mixed_up() {
    let (_tmp, root) = temp();
    let pc = office(&root, "");
    let mine: serde_json::Value = serde_json::from_str(&pc.ok(&["snapshots", "-r", "nas", "--json"])).unwrap();
    let host = mine[0]["hostname"].as_str().unwrap();
    let target = root.join("out");
    let restore = |host: &str| pc.cbr(&["restore", "-r", "nas", "latest", "--job", "office", "--host", host, "--target", target.to_str().unwrap()]);
    assert!(!restore("some-other-host").status.success());
    assert!(!target.exists());
    assert!(restore(host).status.success());
}

#[test]
fn keys_of_another_repository_are_refused() {
    let (_tmp, root) = temp();
    let pc = office(&root.join("a"), "");
    let other = office(&root.join("b"), "");
    std::fs::remove_file(root.join("a/nas/config")).unwrap();
    let wrong = root.join("b/nas/config");
    assert!(pc.fails(&["restore-key", "-r", "nas", wrong.to_str().unwrap()]).contains("do not open any backup"));
    assert!(!root.join("a/nas/config").exists());
    other.ok(&["snapshots", "-r", "nas"]);
}

#[test]
fn drills_pass_and_leave_nothing_behind() {
    let (_tmp, root) = temp();
    let test = if cfg!(windows) { "drill_command = 'dir \"%CBR_DRILL_DIR%\" >nul'" } else { "drill_command = 'grep -rq \"first invoice\" \"$CBR_DRILL_DIR\"'" };
    let pc = office(&root, test);
    let out = pc.ok(&["drill", "--all"]);
    assert!(out.contains("3 of 3 files") && out.contains("drill_command succeeded"), "{out}");
    let scratch = pc.dir.join("state/drill");
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
    let findings: serde_json::Value = serde_json::from_slice(&pc.cbr(&["ready", "--json"]).stdout).unwrap();
    let level = |id: &str| findings.as_array().unwrap().iter().find(|f| f["id"] == id).unwrap()["level"].clone();
    assert_eq!((level("drills"), level("backups"), level("kit")), ("ok".into(), "ok".into(), "advice".into()));

    pc.ok(&["drill", "office", "--keep"]);
    assert_eq!(files(&scratch).len(), 3);
    pc.fails(&["drill", "office", "--keep"]); // the kept files are not replaced
}

#[test]
fn drills_find_damage() {
    let (_tmp, root) = temp();
    let pc = office(&root, "drill_command = 'exit 3'");
    assert!(pc.fails(&["drill", "office"]).contains("drill_command failed"));
    let largest = walkdir::WalkDir::new(root.join("nas/data"))
        .into_iter()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().is_file())
        .max_by_key(|e| e.metadata().unwrap().len())
        .unwrap();
    let mut data = std::fs::read(largest.path()).unwrap();
    let middle = data.len() / 2;
    data[middle] ^= 1;
    std::fs::write(largest.path(), data).unwrap();
    assert!(pc.fails(&["drill", "office"]).contains("could not be restored"));
    assert_eq!(std::fs::read_dir(pc.dir.join("state/drill")).unwrap().count(), 0);
    let ready = pc.cbr(&["ready"]);
    assert_eq!(ready.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&ready.stdout).contains("the last restore drill failed"));
}

#[test]
fn dumps_that_end_too_early_are_found() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("dump");
    let state = |kind: Kind, content: &[u8]| {
        std::fs::write(&file, content).unwrap();
        inspect(&DatabaseConfig { kind, ..Default::default() }, &file)
    };
    let mysql = b"CREATE TABLE t (i int);\n-- Dump completed\n";
    let redis = b"REDIS0011\xfa\x09redis-ver\xff12345678";
    let mongo = b"\x6d\xe2\x99\x81 data \xff\xff\xff\xff";
    for (kind, good) in [(Kind::Mysql, &mysql[..]), (Kind::Mariadb, mysql), (Kind::Redis, redis), (Kind::Mongodb, mongo)] {
        assert!(matches!(state(kind, good), DumpState::Good(_)), "{kind:?}");
        assert!(matches!(state(kind, &good[..good.len() - 3]), DumpState::Bad(_)), "{kind:?} cut off");
        assert!(matches!(state(kind, b""), DumpState::Bad(_)), "{kind:?} empty");
    }
    assert!(matches!(state(Kind::Sqlite, b"not a database"), DumpState::Bad(_)));
    assert!(matches!(state(Kind::Hana, b"anything"), DumpState::Unknown(_)));
}

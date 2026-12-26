//! Disk images and the Backint interface, using the real program.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new(jobs: &str) -> Setup {
        let s = Setup { dir: tempfile::tempdir().unwrap() };
        let d = s.path("").display().to_string();
        let jobs = jobs.replace("DIR", d.trim_end_matches('/'));
        std::fs::write(
            s.path("cbr.toml"),
            format!("[general]\nstate_dir = '{d}/state'\n[repositories.r]\nbackend = 'fs'\noptions = {{ root = '{d}/repo' }}\n{jobs}"),
        )
        .unwrap();
        s.ok(&["init", "-r", "r", "--no-encryption"]);
        s
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn cbr(&self, args: &[&str]) -> Output {
        let path = format!("{}:{}", self.path("bin").display(), std::env::var("PATH").unwrap());
        Command::new(env!("CARGO_BIN_EXE_cbr")).arg("-c").arg(self.path("cbr.toml")).args(args).env("PATH", path).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cbr(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn tool(&self, name: &str, script: &str) {
        std::fs::create_dir_all(self.path("bin")).unwrap();
        std::fs::write(self.path("bin").join(name), format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(self.path("bin").join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Call cbr the way SAP HANA does; returns the output file and success.
    fn backint(&self, function: &str, input: &str) -> (String, bool) {
        let link = self.path("hdbbackint");
        if !link.exists() {
            symlink(env!("CARGO_BIN_EXE_cbr"), &link).unwrap();
        }
        std::fs::write(self.path("in"), format!("#SOFTWAREID \"backint 1.04\" \"HANA HDB server 2.00.070\"\n{input}")).unwrap();
        let status = Command::new(&link)
            .args(["-f", function, "-u", "HDB", "-s", "1700000000000", "-c", "2", "-l", "COMPLETE", "-p"])
            .arg(self.path("cbr.toml"))
            .arg("-i").arg(self.path("in"))
            .arg("-o").arg(self.path("answer"))
            .status()
            .unwrap();
        let text = std::fs::read_to_string(self.path("answer")).unwrap();
        let (first, rest) = text.split_once('\n').unwrap();
        assert!(first.starts_with("#SOFTWAREID \"backint 1.04\" \"cbr "), "{first}");
        (rest.to_string(), status.success())
    }
}

fn mkfifo(path: &Path) {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

#[test]
fn disk_image_round_trip_keeps_holes() {
    let s = Setup::new("[jobs.disk]\nrepository = 'r'\n[[jobs.disk.disks]]\npath = 'DIR/disk.raw'\nname = 'data'\n");
    let mut data = vec![0u8; 40 << 20];
    data[5_000_000..5_500_000].fill(7);
    data[30_000_000..30_000_100].fill(9);
    std::fs::write(s.path("disk.raw"), &data).unwrap();
    s.ok(&["run", "disk"]);
    s.ok(&["restore", "-r", "r", "latest", "-t", s.path("out").to_str().unwrap()]);
    let image = s.path("out/disks/data.img");
    assert!(std::fs::read(&image).unwrap() == data);
    assert!(std::fs::metadata(&image).unwrap().blocks() * 512 < 20 << 20, "empty areas take no space");
}

#[test]
fn lvm_snapshot_is_used_and_removed() {
    let s = Setup::new("[jobs.disk]\nrepository = 'r'\n[[jobs.disk.disks]]\npath = '/dev/vg/root'\nlvm_snapshot = '1G'\n");
    s.tool("lvs", "echo '  vg'");
    s.tool("lvcreate", &format!("echo \"create $*\" >> '{}'", s.path("log").display()));
    s.tool("lvremove", &format!("echo \"remove $*\" >> '{}'", s.path("log").display()));
    // The snapshot device does not exist here, so the job fails, but it must be removed.
    assert!(!s.cbr(&["run", "disk"]).status.success());
    let log = std::fs::read_to_string(s.path("log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert!(lines[0].starts_with("create --snapshot --name cbr_") && lines[0].ends_with("--size 1G /dev/vg/root"), "{log}");
    let name = lines[0].split(' ').nth(3).unwrap();
    assert_eq!(lines[1], format!("remove --force vg/{name}"));
}

#[test]
fn backint_life_of_a_backup() {
    let s = Setup::new("[backint]\nrepository = 'r'\n");
    let (a, b) = (s.path("DB 1_databackup_0_1"), s.path("DB 1_databackup_2_1"));
    mkfifo(&a);
    mkfifo(&b);
    let big: Vec<u8> = (0..9_000_000u32).flat_map(|i| (i.wrapping_mul(2654435761)).to_le_bytes()).take(9_000_000).collect();
    // Like HANA, fill the second pipe before the first.
    let writer = {
        let (a, b, big) = (a.clone(), b.clone(), big.clone());
        std::thread::spawn(move || {
            std::fs::File::options().write(true).open(b).unwrap().write_all(&big).unwrap();
            std::fs::File::options().write(true).open(a).unwrap().write_all(b"topology").unwrap();
        })
    };
    let (qa, qb) = (format!("\"{}\"", a.display()), format!("\"{}\"", b.display()));
    let (out, ok) = s.backint("backup", &format!("#PIPE {qa}\n#PIPE {qb} 9000000\n"));
    writer.join().unwrap();
    assert!(ok, "{out}");
    let id_of = |line: &str| line.split('"').nth(1).unwrap().to_string();
    let lines: Vec<&str> = out.lines().collect();
    let (ida, idb) = (id_of(lines[0]), id_of(lines[1]));
    assert_eq!(out, format!("#SAVED \"{ida}\" {qa} 8\n#SAVED \"{idb}\" {qb} 9000000\n"));

    let (out, _) = s.backint("inquire", &format!("#NULL\n#NULL {qa}\n#EBID \"{idb}\" {qb}\n#EBID \"none\" {qb}\n#NULL \"/other\"\n"));
    for line in [
        format!("#BACKUP \"{ida}\" {qa}"),
        format!("#BACKUP \"{idb}\" {qb}"),
        format!("#NOTFOUND \"none\" {qb}"),
        "#NOTFOUND \"/other\"".to_string(),
    ] {
        assert!(out.lines().any(|l| l == line), "{line} not in\n{out}");
    }

    // Restore into another pipe, and the newest version without giving an id.
    let target = s.path("target pipe");
    mkfifo(&target);
    let reader = {
        let target = target.clone();
        std::thread::spawn(move || {
            let mut data = Vec::new();
            std::fs::File::open(target).unwrap().read_to_end(&mut data).unwrap();
            data
        })
    };
    let file = s.path("plain");
    let (out, ok) = s.backint("restore", &format!("#EBID \"{idb}\" {qb} \"{}\"\n#NULL {qa} \"{}\"\n#NULL \"/none\"\n", target.display(), file.display()));
    assert!(ok);
    assert_eq!(out, format!("#RESTORED \"{idb}\" {qb}\n#RESTORED \"{ida}\" {qa}\n#NOTFOUND \"/none\"\n"));
    assert!(reader.join().unwrap() == big);
    assert_eq!(std::fs::read(&file).unwrap(), b"topology");

    // A retention policy for all jobs must not touch HANA's backups.
    s.ok(&["forget", "-r", "r", "--keep-last", "1", "--prune"]);
    let (out, _) = s.backint("delete", &format!("#EBID \"{ida}\" {qa}\n#EBID \"{ida}x\" {qa}\n"));
    assert_eq!(out, format!("#DELETED \"{ida}\" {qa}\n#NOTFOUND \"{ida}x\" {qa}\n"));
    assert_eq!(s.backint("inquire", "#NULL\n").0, format!("#BACKUP \"{idb}\" {qb}\n"));

    let (out, ok) = s.backint("backup", "#FILE \"/does/not/exist\"\n");
    assert_eq!((out.as_str(), ok), ("#ERROR \"/does/not/exist\"\n", false));
}

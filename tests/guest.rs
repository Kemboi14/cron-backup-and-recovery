//! Files inside disk images. Needs mkfs.ext4 and sfdisk; without them, as on macOS, it is skipped.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Command, Stdio};

fn tool(name: &str) -> Option<String> {
    ["/usr/sbin", "/sbin", "/usr/bin", "/bin"].iter().map(|d| format!("{d}/{name}")).find(|p| Path::new(p).exists())
}

fn cbr(dir: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_cbr")).arg("-c").arg(dir.join("c.toml")).args(args).output().unwrap();
    (out.status.code().unwrap(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

#[test]
fn files_come_out_of_a_partitioned_disk() {
    let (Some(mkfs), Some(sfdisk)) = (tool("mkfs.ext4"), tool("sfdisk")) else {
        eprintln!("skipped: no mkfs.ext4 or sfdisk");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("etc/deep/er")).unwrap();
    std::fs::write(src.join("etc/hosts"), "the hosts").unwrap();
    let mut noise = vec![0; 5_000_000];
    blake3::Hasher::new().update(b"x").finalize_xof().fill(&mut noise);
    std::fs::write(src.join("etc/deep/er/noise"), &noise).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", src.join("etc/link")).unwrap();

    // The second partition, at 9 MiB
    let part = dir.join("part");
    let run = |c: &mut Command| assert!(c.stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success());
    std::fs::File::create(&part).unwrap().set_len(24 << 20).unwrap();
    run(Command::new(mkfs).arg("-q").arg("-d").arg(&src).arg(&part));
    let mut disk = vec![0; 40 << 20];
    disk[9 << 20..][..24 << 20].copy_from_slice(&std::fs::read(&part).unwrap());
    for kind in ["gpt", "dos"] {
        let image = dir.join(format!("{kind}.raw"));
        std::fs::write(&image, &disk).unwrap();
        let mut c = Command::new(&sfdisk).arg("-q").arg(&image).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        std::io::Write::write_all(&mut c.stdin.take().unwrap(), format!("label: {kind}\nstart=2048,size=8M\nstart=18432,size=24M\n").as_bytes()).unwrap();
        assert!(c.wait().unwrap().success());
    }
    let d = dir.display();
    let disks: String = ["gpt", "dos"].iter().map(|k| format!("[[jobs.j.disks]]\npath = '{d}/{k}.raw'\nname = '{k}'\n")).collect();
    std::fs::write(dir.join("c.toml"), format!("[general]\nstate_dir = '{d}/state'\n[repositories.r]\nbackend = 'fs'\noptions = {{ root = '{d}/repo' }}\n[jobs.j]\nrepository = 'r'\n{disks}")).unwrap();
    assert_eq!(cbr(dir, &["init", "-r", "r", "--no-encryption"]).0, 0);
    let (code, text) = cbr(dir, &["run", "j"]);
    assert_eq!(code, 0, "{text}");

    for kind in ["gpt", "dos"] {
        let image = format!("{kind}.img");
        let files = |more: &[&str]| cbr(dir, &[&["vm-files", "-r", "r", "latest", &image], more].concat());
        let (code, text) = files(&[]);
        assert!(code == 0 && text.contains("disk0-part2") && text.contains("Linux (ext)"), "{text}");
        assert!(files(&["disk0-part2/etc"]).1.contains("hosts"));
        let out = dir.join(format!("out-{kind}"));
        let to = out.to_str().unwrap();
        let (code, text) = files(&["disk0-part2/etc", "--target", to]);
        assert!(code == 3 && text.contains("2 files") && text.contains("/etc/link: a link"), "{text}");
        assert_eq!(std::fs::read_to_string(out.join("etc/hosts")).unwrap(), "the hosts");
        assert!(std::fs::read(out.join("etc/deep/er/noise")).unwrap() == noise);
        assert!(std::fs::symlink_metadata(out.join("etc/link")).is_err());
        // Nothing that exists is replaced.
        assert_ne!(files(&["disk0-part2/etc/hosts", "--target", out.join("etc").to_str().unwrap()]).0, 0);
        assert_ne!(files(&["disk0-part2/../../etc/passwd"]).0, 0);
        assert_ne!(files(&["disk0-part9/etc"]).0, 0);
    }
}

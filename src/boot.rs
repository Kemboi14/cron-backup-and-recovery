//! Use the disks of a backup without restoring them: over NBD (network block device), and to
//! start the machine with QEMU. The backup is never changed.

use crate::disk::Shared;
use crate::guest;
use anyhow::{bail, Context, Result};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info};

// ---- NBD -----------------------------------------------------------------

const OPTION: u64 = 0x4948_4156_454F_5054; // IHAVEOPT
const REPLY: u64 = 0x0003_e889_0455_65a9;
/// More than any client asks for at once.
const MAX_READ: u32 = 32 << 20;
/// has flags, read-only, several connections see the same
const FLAGS: u16 = 1 | 2 | 1 << 8;

type Disks = Arc<Vec<(String, Shared)>>;

fn number<const N: usize>(r: &mut dyn Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn reply(w: &mut dyn Write, option: u32, kind: u32, data: &[u8]) -> io::Result<()> {
    w.write_all(&REPLY.to_be_bytes())?;
    w.write_all(&option.to_be_bytes())?;
    w.write_all(&kind.to_be_bytes())?;
    w.write_all(&(data.len() as u32).to_be_bytes())?;
    w.write_all(data)
}

/// Talk to one client until it leaves.
fn serve_client(disks: &Disks, r: &mut dyn Read, w: &mut dyn Write) -> io::Result<()> {
    w.write_all(b"NBDMAGICIHAVEOPT")?;
    w.write_all(&3u16.to_be_bytes())?; // fixed newstyle, no zeroes
    w.flush()?;
    let no_zeroes = u32::from_be_bytes(number(r)?) & 2 != 0;
    let find = |name: &[u8]| disks.iter().find(|(n, _)| n.as_bytes() == name || (name.is_empty() && disks.len() == 1)).map(|(_, d)| d.clone());
    let disk = loop {
        if u64::from_be_bytes(number(r)?) != OPTION {
            return Err(io::Error::other("not an NBD client"));
        }
        let (option, len) = (u32::from_be_bytes(number(r)?), u32::from_be_bytes(number(r)?));
        if len > 64 << 10 {
            return Err(io::Error::other("option too long"));
        }
        let mut data = vec![0; len as usize];
        r.read_exact(&mut data)?;
        match option {
            // The old way to choose a disk: no answer but the size.
            1 => {
                let disk = find(&data).ok_or_else(|| io::Error::other("unknown disk"))?;
                w.write_all(&disk.size().to_be_bytes())?;
                w.write_all(&FLAGS.to_be_bytes())?;
                if !no_zeroes {
                    w.write_all(&[0; 124])?;
                }
                w.flush()?;
                break disk;
            }
            2 => {
                reply(w, option, 1, &[])?;
                return w.flush();
            }
            3 => {
                for (name, _) in disks.iter() {
                    reply(w, option, 2, &[&(name.len() as u32).to_be_bytes(), name.as_bytes()].concat())?;
                }
                reply(w, option, 1, &[])?;
            }
            6 | 7 => {
                let name = data.get(..4).map(|l| u32::from_be_bytes(l.try_into().unwrap()) as usize).and_then(|n| data.get(4..n.checked_add(4)?));
                match name.and_then(find) {
                    Some(disk) => {
                        reply(w, option, 3, &[&0u16.to_be_bytes()[..], &disk.size().to_be_bytes(), &FLAGS.to_be_bytes()].concat())?;
                        reply(w, option, 1, &[])?;
                        if option == 7 {
                            w.flush()?;
                            break disk;
                        }
                    }
                    None => reply(w, option, 0x8000_0006, b"there is no such disk")?,
                }
            }
            _ => reply(w, option, 0x8000_0001, &[])?,
        }
        w.flush()?;
    };
    let mut buf = Vec::new();
    loop {
        if u32::from_be_bytes(number(r)?) != 0x2560_9513 {
            return Err(io::Error::other("unexpected data"));
        }
        let (_flags, kind) = (number::<2>(r)?, u16::from_be_bytes(number(r)?));
        let handle: [u8; 8] = number(r)?;
        let (at, len) = (u64::from_be_bytes(number(r)?), u32::from_be_bytes(number(r)?));
        let error: u32 = match kind {
            0 if len > MAX_READ => 22, // EINVAL
            0 => {
                buf.resize(len as usize, 0);
                match disk.read_at(at, &mut buf) {
                    Ok(()) => 0,
                    Err(e) => {
                        tracing::warn!("reading the backup: {e}");
                        5 // EIO
                    }
                }
            }
            1 => {
                io::copy(&mut r.take(len.into()), &mut io::sink())?;
                1 // EPERM: read-only
            }
            2 => return Ok(()),
            3 => 0,
            _ => 22,
        };
        w.write_all(&0x6744_6698u32.to_be_bytes())?;
        w.write_all(&error.to_be_bytes())?;
        w.write_all(&handle)?;
        if kind == 0 && error == 0 {
            w.write_all(&buf)?;
        }
        w.flush()?;
    }
}

fn client(disks: Disks, r: impl Read + Send + 'static, w: impl Write + Send + 'static) {
    std::thread::spawn(move || {
        if let Err(e) = serve_client(&disks, &mut BufReader::new(r), &mut BufWriter::with_capacity(256 << 10, w)) {
            debug!("NBD client left: {e}");
        }
    });
}

/// Serve disks on a TCP address. NBD has no passwords: whoever reaches it can read them.
pub fn serve_tcp(disks: Vec<(String, Shared)>, address: SocketAddr) -> Result<SocketAddr> {
    let listener = TcpListener::bind(address).with_context(|| format!("listening on {address}"))?;
    let address = listener.local_addr()?;
    let disks = Arc::new(disks);
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let _ = s.set_nodelay(true);
            if let Ok(w) = s.try_clone() {
                client(disks.clone(), s, w);
            }
        }
    });
    Ok(address)
}

#[cfg(unix)]
fn serve_unix(disks: Vec<(String, Shared)>, path: &Path) -> Result<()> {
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    let disks = Arc::new(disks);
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            if let Ok(w) = s.try_clone() {
                client(disks.clone(), s, w);
            }
        }
    });
    Ok(())
}

// ---- QEMU ----------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BootOptions {
    pub memory_mb: u32,
    pub cpus: u32,
    /// sata, virtio, scsi or ide
    pub bus: String,
    /// UEFI firmware. Default: found by itself if the machine needs it.
    pub uefi: Option<PathBuf>,
    /// Connect it to the network. Dangerous while the real machine runs.
    pub network: bool,
    /// Port on this computer where its screen can be seen with a VNC viewer.
    pub vnc_port: u16,
    /// Take a picture of the screen after this time, then stop.
    pub screenshot: Option<(PathBuf, Duration)>,
}

const FIRMWARE: [&str; 6] = [
    "/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/edk2/ovmf/OVMF_CODE.fd",
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd", "/usr/share/qemu/OVMF.fd", "/usr/share/ovmf/OVMF.fd",
];

/// Whether the machine starts with UEFI: it has a boot loader for that and none for a BIOS.
fn needs_uefi(disks: &[(String, Shared)]) -> bool {
    let bios = disks.first().and_then(|(_, d)| crate::disk::take(&**d, 0, 440).ok()).is_some_and(|b| b.iter().any(|x| *x != 0));
    let efi = || guest::volumes(disks).is_ok_and(|v| v.iter().filter(|v| v.about == "FAT").any(|v| guest::list(&v_slice(v), &format!("{}/EFI", v.name)).is_ok()));
    !bios && efi()
}

fn v_slice(v: &guest::Volume) -> [guest::Volume; 1] {
    [v.clone()]
}

/// A private folder for sockets; deleted when dropped.
struct Private(PathBuf);

impl Private {
    fn create() -> Result<Private> {
        let dir = std::env::temp_dir().join(format!("cbr-{}", &crate::repo::Repo::new_snapshot_id()[..12]));
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&dir)?;
        Ok(Private(dir))
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Start a machine from its backup and wait until it is switched off. What it writes goes to a
/// temporary file and is lost at the end. Blocks.
pub fn start(name: &str, disks: Vec<(String, Shared)>, o: &BootOptions) -> Result<()> {
    if !["sata", "virtio", "scsi", "ide"].contains(&o.bus.as_str()) {
        bail!("the bus must be sata, virtio, scsi or ide");
    }
    if o.vnc_port < 5900 {
        bail!("the VNC port must be 5900 or higher");
    }
    let uefi = match &o.uefi {
        Some(f) => Some(f.clone()),
        None if needs_uefi(&disks) => Some(FIRMWARE.iter().map(PathBuf::from).find(|p| p.exists()).context(
            "this machine starts with UEFI. Install the firmware (package ovmf or edk2-ovmf), or name it with --uefi",
        )?),
        None => None,
    };
    let count = disks.len();
    let names: Vec<String> = (0..count).map(|i| format!("disk{i}")).collect();
    let served = names.iter().cloned().zip(disks.into_iter().map(|(_, d)| d)).collect();
    let private = Private::create()?;
    #[cfg(unix)]
    let server = {
        let socket = private.0.join("nbd");
        serve_unix(served, &socket)?;
        format!("file.server.type=unix,file.server.path={}", socket.display().to_string().replace(',', ",,"))
    };
    #[cfg(not(unix))]
    let server = {
        let a = serve_tcp(served, "127.0.0.1:0".parse()?)?;
        format!("file.server.type=inet,file.server.host=127.0.0.1,file.server.port={}", a.port())
    };

    let mut q = Command::new("qemu-system-x86_64");
    q.args(["-name", &name.replace(',', ",,"), "-m", &o.memory_mb.to_string(), "-smp", &o.cpus.to_string(), "-machine", "q35", "-display", "none", "-monitor", "stdio"]);
    q.args(["-vnc", &format!("127.0.0.1:{}", o.vnc_port - 5900), "-usb", "-device", "usb-tablet", "-rtc", "base=utc"]);
    // Fast if the computer can do it, slow otherwise.
    q.args(if cfg!(windows) { ["-accel", "whpx,kernel-irqchip=off", "-accel", "tcg"] } else { ["-accel", "kvm", "-accel", "tcg"] });
    if std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok() {
        q.args(["-cpu", "host"]);
    } else {
        q.args(["-cpu", "max"]);
    }
    if let Some(f) = &uefi {
        q.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", f.display().to_string().replace(',', ",,"))]);
    }
    if o.network {
        q.args(["-nic", "user,model=e1000"]);
    } else {
        q.args(["-nic", "none"]);
    }
    match o.bus.as_str() {
        "scsi" => drop(q.args(["-device", "virtio-scsi-pci,id=bus"])),
        "ide" => drop(q.args(["-device", "piix3-ide,id=bus"])),
        _ => {}
    }
    for (i, export) in names.iter().enumerate() {
        q.args(["-drive", &format!("driver=raw,file.driver=nbd,{server},file.export={export},if=none,id=d{i},snapshot=on,cache=unsafe")]);
        let device = match o.bus.as_str() {
            "virtio" => format!("virtio-blk-pci,drive=d{i}"),
            "scsi" => format!("scsi-hd,drive=d{i},bus=bus.0"),
            "ide" => format!("ide-hd,drive=d{i},bus=bus.{},unit={}", i / 2, i % 2),
            _ => format!("ide-hd,drive=d{i},bus=ide.{i}"),
        };
        q.args(["-device", &format!("{device},bootindex={i}")]);
    }
    let mut child = q
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot start qemu-system-x86_64. Install QEMU (package qemu-system-x86 or qemu-kvm)")?;
    let mut errors = child.stderr.take().expect("piped");
    let errors = std::thread::spawn(move || {
        let mut t = String::new();
        let _ = errors.read_to_string(&mut t);
        t
    });
    let mut monitor = child.stdin.take().expect("piped");
    if let Some((file, after)) = &o.screenshot {
        info!("'{name}' starts from the backup; the picture is taken in {} seconds", after.as_secs());
        let until = std::time::Instant::now() + *after;
        while std::time::Instant::now() < until && child.try_wait()?.is_none() {
            std::thread::sleep(Duration::from_millis(200));
        }
        let made = private.0.join("screen.png");
        let _ = writeln!(monitor, "screendump {} -f png", made.display());
        let _ = monitor.flush();
        let whole = |p: &Path| std::fs::read(p).ok().filter(|d| d.ends_with(b"IEND\xaeB`\x82"));
        let mut picture = None;
        for _ in 0..50 {
            picture = whole(&made);
            if picture.is_some() || child.try_wait()?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = writeln!(monitor, "quit");
        drop(monitor);
        let _ = child.wait();
        let Some(picture) = picture else {
            bail!("QEMU gave no picture: {}", errors.join().unwrap_or_default().trim());
        };
        return std::fs::write(file, picture).with_context(|| format!("writing {}", file.display()));
    }
    info!("'{name}' starts from the backup. Its screen: vnc://127.0.0.1:{}", o.vnc_port);
    let status = child.wait()?;
    drop(monitor);
    if !status.success() {
        bail!("QEMU stopped with an error: {}", errors.join().unwrap_or_default().trim());
    }
    Ok(())
}

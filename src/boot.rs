//! Use the disks of a backup without restoring them: over NBD (network block device), and to
//! start the machine with QEMU. The backup is never changed.

use crate::disk::Shared;
use crate::guest;
use anyhow::{bail, Context, Result};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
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
    /// Keep what the machine writes in this folder.
    pub keep: Option<Changes>,
}

impl Default for BootOptions {
    fn default() -> Self {
        BootOptions { memory_mb: 2048, cpus: 2, bus: "sata".into(), uefi: None, network: false, vnc_port: 5930, screenshot: None, keep: None }
    }
}

/// Tests in a restore drill that machines start from their backup.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootTest {
    /// Names or patterns of the machines. Default: all.
    #[serde(default)]
    pub machines: Vec<String>,
    /// MiB. Default: 2048.
    pub memory: Option<u32>,
    pub cpus: Option<u32>,
    /// How the disks are connected: sata (default), virtio, scsi or ide.
    pub bus: Option<String>,
    pub uefi: Option<PathBuf>,
    /// A TCP port on which the machine must answer, e.g. 22, 80 or 3389. Without it, only a
    /// person can tell from the picture of the screen whether it really started.
    pub port: Option<u16>,
    /// Fixed address of the machine with the size of its network, e.g. "192.168.1.10/24". Not
    /// needed if it uses DHCP.
    pub address: Option<String>,
    /// Longest time to wait. Default: 300 with a port, 120 without.
    pub wait_secs: Option<u64>,
    /// Do not restore the files of the job in the drill as well: quicker for big machines.
    #[serde(default)]
    pub only: bool,
}

impl BootTest {
    pub fn validate(&self) -> Result<()> {
        crate::backup::build_globset(&self.machines).context("boot_test: machines")?;
        check_bus(self.bus.as_deref().unwrap_or("sata"))?;
        if self.memory.is_some_and(|m| m < 16) || self.cpus == Some(0) || self.wait_secs == Some(0) {
            bail!("boot_test: memory must be 16 or more, cpus and wait_secs 1 or more");
        }
        if let Some(a) = &self.address {
            network_for(a)?;
            if self.port.is_none() {
                bail!("boot_test: address is of use only with a port");
            }
        }
        Ok(())
    }

    pub fn covers(&self, name: &str) -> bool {
        self.machines.is_empty() || crate::backup::build_globset(&self.machines).is_ok_and(|g| g.is_match(name))
    }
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
        #[cfg_attr(not(unix), allow(unused_mut))]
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

fn check_bus(bus: &str) -> Result<()> {
    if !["sata", "virtio", "scsi", "ide"].contains(&bus) {
        bail!("the bus must be sata, virtio, scsi or ide");
    }
    Ok(())
}

/// QEMU network settings in which a machine with this fixed address can be reached.
fn network_for(address: &str) -> Result<(std::net::Ipv4Addr, String)> {
    let wrong = || format!("'{address}' is not an address like 192.168.1.10/24");
    let (ip, bits) = address.split_once('/').with_context(wrong)?;
    let (ip, bits): (std::net::Ipv4Addr, u32) = (ip.parse().with_context(wrong)?, bits.parse().with_context(wrong)?);
    if !(8..=28).contains(&bits) {
        bail!("{}", wrong());
    }
    let mask = u32::MAX << (32 - bits);
    let (net, me) = (u32::from(ip) & mask, u32::from(ip));
    let last = net | !mask;
    // Usually one of these is the gateway that the machine expects.
    let mut free = [net + 1, last - 1, net + 2].into_iter().filter(|a| *a != me).map(std::net::Ipv4Addr::from);
    let (host, dns) = (free.next().expect("three"), free.next().expect("three"));
    Ok((ip, format!(",net={}/{bits},host={host},dns={dns}", std::net::Ipv4Addr::from(net))))
}

/// Counts what is read from a disk.
struct Counted(Shared, Arc<AtomicU64>);

impl crate::disk::Disk for Counted {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&self, at: u64, buf: &mut [u8]) -> io::Result<()> {
        self.1.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.0.read_at(at, buf)
    }
}

fn quoted(path: &Path) -> String {
    path.display().to_string().replace(',', ",,")
}

/// The disks of a backup, offered to programs of this computer as disk0, disk1, ...
struct Offer {
    names: Vec<String>,
    /// `key=value` options for the NBD driver of QEMU
    server: Vec<(&'static str, String)>,
    private: Private,
}

impl Offer {
    fn new(disks: Vec<(String, Shared)>) -> Result<Offer> {
        let names: Vec<String> = (0..disks.len()).map(|i| format!("disk{i}")).collect();
        let served = names.iter().cloned().zip(disks.into_iter().map(|(_, d)| d)).collect();
        let private = Private::create()?;
        #[cfg(unix)]
        let server = {
            let socket = private.0.join("nbd");
            serve_unix(served, &socket)?;
            vec![("type", "unix".to_string()), ("path", socket.display().to_string())]
        };
        #[cfg(not(unix))]
        let server = {
            let a = serve_tcp(served, "127.0.0.1:0".parse()?)?;
            vec![("type", "inet".to_string()), ("host", "127.0.0.1".into()), ("port", a.port().to_string())]
        };
        Ok(Offer { names, server, private })
    }

    /// Options for a disk below `prefix`, e.g. "file".
    fn options(&self, prefix: &str, export: &str) -> String {
        let server: String = self.server.iter().map(|(k, v)| format!(",{prefix}.server.{k}={}", v.replace(',', ",,"))).collect();
        format!("{prefix}.driver=nbd{server},{prefix}.export={export}")
    }

    fn json(&self, export: &str) -> serde_json::Value {
        let server: serde_json::Map<String, serde_json::Value> = self.server.iter().map(|(k, v)| (k.to_string(), v.clone().into())).collect();
        serde_json::json!({ "driver": "raw", "file": { "driver": "nbd", "server": server, "export": export } })
    }
}

/// A folder for what a machine writes, so that it can be stopped and started again.
#[derive(Debug, Clone)]
pub struct Changes {
    pub dir: PathBuf,
    /// The snapshot and machine that the changes belong to.
    pub of: String,
}

impl Changes {
    fn file(&self, i: usize) -> PathBuf {
        self.dir.join(format!("disk{i}.changes.qcow2"))
    }

    /// Create the files, unless they exist. Changes make sense only on top of the same backup.
    fn prepare(&self, sizes: &[u64]) -> Result<()> {
        let label = self.dir.join("belongs-to.txt");
        match std::fs::read_to_string(&label) {
            Ok(of) if of.trim() == self.of => return Ok(()),
            Ok(of) => bail!("{} has the changes of another backup: {}", self.dir.display(), of.trim()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", label.display())),
        }
        if std::fs::read_dir(&self.dir).is_ok_and(|mut d| d.next().is_some()) {
            bail!("{} is not empty; name a new folder", self.dir.display());
        }
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.recursive(true).create(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        for (i, size) in sizes.iter().enumerate() {
            qemu_img(&["create".as_ref(), "-q".as_ref(), "-f".as_ref(), "qcow2".as_ref(), self.file(i).as_os_str(), size.to_string().as_ref()])?;
        }
        // Last, so that a half-made folder is not taken for a good one.
        std::fs::write(&label, format!("{}\n", self.of)).with_context(|| format!("writing {}", label.display()))
    }
}

fn qemu_img(args: &[&std::ffi::OsStr]) -> Result<()> {
    let out = Command::new("qemu-img").args(args).stdin(Stdio::null()).output().context("cannot start qemu-img. Install it (package qemu-utils or qemu-img)")?;
    if !out.status.success() {
        bail!("qemu-img: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Join the backup and the kept changes into complete disks in the same folder, which need cbr
/// no more. Returns them. Blocks.
pub fn merge(disks: Vec<(String, Shared)>, changes: &Changes) -> Result<Vec<PathBuf>> {
    let count = disks.len();
    if !changes.dir.join("belongs-to.txt").exists() {
        bail!("{} has no kept changes", changes.dir.display());
    }
    changes.prepare(&[])?;
    let offer = Offer::new(disks)?;
    let mut out = Vec::new();
    for i in 0..count {
        let target = changes.dir.join(format!("disk{i}.qcow2"));
        if target.exists() {
            bail!("{} exists already", target.display());
        }
        let part = changes.dir.join(format!("disk{i}.qcow2.part"));
        let source = serde_json::json!({ "driver": "qcow2", "file": { "driver": "file", "filename": changes.file(i) }, "backing": offer.json(&offer.names[i]) });
        info!("writing {}", target.display());
        qemu_img(&["convert".as_ref(), "-O".as_ref(), "qcow2".as_ref(), format!("json:{source}").as_ref(), part.as_os_str()])?;
        std::fs::rename(&part, &target)?;
        out.push(target);
    }
    Ok(out)
}

/// A running QEMU; stopped when dropped.
struct Running {
    child: std::process::Child,
    monitor: std::process::ChildStdin,
    errors: Option<std::thread::JoinHandle<String>>,
    read: Arc<AtomicU64>,
    offer: Offer,
}

impl Running {
    /// `nic`: the network settings of QEMU. `screen`: whether to offer it over VNC.
    fn launch(name: &str, disks: Vec<(String, Shared)>, o: &BootOptions, nic: &str, screen: bool) -> Result<Running> {
        check_bus(&o.bus)?;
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
        if let Some(changes) = &o.keep {
            changes.prepare(&disks.iter().map(|(_, d)| d.size()).collect::<Vec<_>>())?;
        }
        let read = Arc::new(AtomicU64::new(0));
        let offer = Offer::new(disks.into_iter().map(|(n, d)| (n, Arc::new(Counted(d, read.clone())) as Shared)).collect())?;

        let mut q = Command::new("qemu-system-x86_64");
        q.args(["-name", &name.replace(',', ",,"), "-m", &o.memory_mb.to_string(), "-smp", &o.cpus.to_string(), "-machine", "q35", "-display", "none", "-monitor", "stdio"]);
        if screen {
            q.args(["-vnc", &format!("127.0.0.1:{}", o.vnc_port - 5900)]);
        }
        q.args(["-usb", "-device", "usb-tablet", "-rtc", "base=utc", "-nic", nic]);
        // Fast if the computer can do it, slow otherwise.
        q.args(if cfg!(windows) { ["-accel", "whpx,kernel-irqchip=off", "-accel", "tcg"] } else { ["-accel", if cfg!(target_os = "macos") { "hvf" } else { "kvm" }, "-accel", "tcg"] });
        if std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok() {
            q.args(["-cpu", "host"]);
        } else {
            q.args(["-cpu", "max"]);
        }
        if let Some(f) = &uefi {
            q.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", quoted(f))]);
        }
        match o.bus.as_str() {
            "scsi" => drop(q.args(["-device", "virtio-scsi-pci,id=bus"])),
            "ide" => drop(q.args(["-device", "piix3-ide,id=bus"])),
            _ => {}
        }
        for (i, export) in offer.names.iter().enumerate() {
            let drive = match &o.keep {
                None => format!("driver=raw,{},if=none,id=d{i},snapshot=on,cache=unsafe", offer.options("file", export)),
                Some(c) => format!(
                    "driver=qcow2,file.driver=file,file.filename={},backing.driver=raw,{},if=none,id=d{i}",
                    quoted(&c.file(i)), offer.options("backing.file", export)
                ),
            };
            q.args(["-drive", &drive]);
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
        let monitor = child.stdin.take().expect("piped");
        Ok(Running { child, monitor, errors: Some(errors), read, offer })
    }

    fn stopped(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    /// Stop it, and return what QEMU complained about.
    fn stop(&mut self) -> String {
        let _ = writeln!(self.monitor, "quit");
        let _ = self.monitor.flush();
        for _ in 0..25 {
            if self.child.try_wait().is_ok_and(|s| s.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.errors.take().and_then(|e| e.join().ok()).unwrap_or_default().trim().to_string()
    }

    /// A PNG of the screen.
    fn picture(&mut self) -> Option<Vec<u8>> {
        let made = self.offer.private.0.join("screen.png");
        let _ = std::fs::remove_file(&made);
        let _ = writeln!(self.monitor, "screendump {} -f png", made.display());
        let _ = self.monitor.flush();
        for _ in 0..50 {
            if let Some(d) = std::fs::read(&made).ok().filter(|d| d.ends_with(b"IEND\xaeB`\x82")) {
                return Some(d);
            }
            if self.stopped().unwrap_or(true) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        None
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.errors.is_some() {
            self.stop();
        }
    }
}

/// Start a machine from its backup and wait until it is switched off. What it writes goes to a
/// temporary file and is lost at the end, unless `keep` is set. Blocks.
pub fn start(name: &str, disks: Vec<(String, Shared)>, o: &BootOptions) -> Result<()> {
    let mut vm = Running::launch(name, disks, o, if o.network { "user,model=e1000" } else { "none" }, true)?;
    if let Some((file, after)) = &o.screenshot {
        info!("'{name}' starts from the backup; the picture is taken in {} seconds", after.as_secs());
        let until = Instant::now() + *after;
        while Instant::now() < until && !vm.stopped()? {
            std::thread::sleep(Duration::from_millis(200));
        }
        let picture = vm.picture();
        let errors = vm.stop();
        let Some(picture) = picture else { bail!("QEMU gave no picture: {errors}") };
        return std::fs::write(file, picture).with_context(|| format!("writing {}", file.display()));
    }
    info!("'{name}' starts from the backup. Its screen: vnc://127.0.0.1:{}", o.vnc_port);
    let status = vm.child.wait()?;
    let errors = vm.stop();
    if !status.success() {
        bail!("QEMU stopped with an error: {errors}");
    }
    Ok(())
}

/// Whether a service answers. A connection alone proves nothing: QEMU accepts it on behalf of
/// the machine.
fn answers(at: SocketAddr, port: u16) -> bool {
    let talk = || -> io::Result<bool> {
        let mut s = std::net::TcpStream::connect_timeout(&at, Duration::from_secs(2))?;
        let mut byte = [0; 1];
        // Many services speak first.
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        match s.read(&mut byte) {
            Ok(n) => return Ok(n == 1),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(e),
        }
        // Remote Desktop has a greeting of its own; others at least complain about this one.
        s.write_all(match port {
            3389 => b"\x03\x00\x00\x13\x0e\xe0\x00\x00\x00\x00\x00\x01\x00\x08\x00\x03\x00\x00\x00",
            _ => b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n",
        })?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        Ok(s.read(&mut byte)? == 1)
    };
    talk().unwrap_or(false)
}

/// A machine that finds no system on its disk reads next to nothing.
const SYSTEM_BYTES: u64 = 4 << 20;

/// Start a machine from its backup, cut off from every network, and see whether it comes up.
/// Returns what was seen, and a picture of its screen whether it worked or not. Blocks.
pub fn test(name: &str, disks: Vec<(String, Shared)>, t: &BootTest) -> (Result<String>, Option<Vec<u8>>) {
    let mut picture = None;
    let result = run_test(name, disks, t, &mut picture);
    (result, picture)
}

fn run_test(name: &str, disks: Vec<(String, Shared)>, t: &BootTest, picture: &mut Option<Vec<u8>>) -> Result<String> {
    let default = BootOptions::default();
    let o = BootOptions {
        memory_mb: t.memory.unwrap_or(default.memory_mb),
        cpus: t.cpus.unwrap_or(default.cpus),
        bus: t.bus.clone().unwrap_or(default.bus.clone()),
        uefi: t.uefi.clone(),
        ..default
    };
    let wait = Duration::from_secs(t.wait_secs.unwrap_or(if t.port.is_some() { 300 } else { 120 }));
    let (nic, at) = match t.port {
        None => ("none".to_string(), None),
        Some(port) => {
            let at = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
            let (ip, net) = match &t.address {
                Some(a) => network_for(a).map(|(ip, net)| (ip.to_string(), net))?,
                None => Default::default(),
            };
            (format!("user,model=e1000,restrict=on{net},hostfwd=tcp:127.0.0.1:{}-{ip}:{port}", at.port()), Some((at, port)))
        }
    };
    info!("boot test: '{name}' starts from the backup");
    let begun = Instant::now();
    let mut vm = Running::launch(name, disks, &o, &nic, false)?;
    let mut answered = None;
    while begun.elapsed() < wait && answered.is_none() {
        if vm.stopped()? {
            let errors = vm.stop();
            bail!("it switched itself off after {} seconds{}{errors}", begun.elapsed().as_secs(), if errors.is_empty() { "" } else { ": " });
        }
        if let Some((at, port)) = at {
            answered = answers(at, port).then(|| begun.elapsed().as_secs());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    *picture = vm.picture();
    let read = vm.read.load(Ordering::Relaxed);
    vm.stop();
    match (t.port, answered) {
        (Some(port), Some(secs)) => Ok(format!("started and answered on port {port} after {secs} seconds")),
        (Some(port), None) => bail!("nothing answered on port {port} within {} seconds", wait.as_secs()),
        _ if read < SYSTEM_BYTES => bail!("it found nothing to start on its disks"),
        _ => Ok(format!(
            "started and still ran after {} seconds; look at the picture of its screen to be sure, or set a `port`", wait.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_for_fixed_addresses() {
        let net = |a| network_for(a).map(|(ip, n)| format!("{ip}{n}")).unwrap();
        assert_eq!(net("192.168.1.10/24"), "192.168.1.10,net=192.168.1.0/24,host=192.168.1.1,dns=192.168.1.254");
        assert_eq!(net("10.0.0.1/8"), "10.0.0.1,net=10.0.0.0/8,host=10.255.255.254,dns=10.0.0.2");
        for wrong in ["10.0.0.1", "10.0.0.1/30", "x/24", "10.0.0.1/99", "10.0.0.1/24,x"] {
            assert!(network_for(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_silent_port_is_no_answer() {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = silent.local_addr().unwrap();
        std::thread::spawn(move || drop(silent.accept()));
        assert!(!answers(at, 22), "closed at once");
        let ssh = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = ssh.local_addr().unwrap();
        std::thread::spawn(move || ssh.accept().unwrap().0.write_all(b"SSH-2.0-x\r\n"));
        assert!(answers(at, 22));
    }
}

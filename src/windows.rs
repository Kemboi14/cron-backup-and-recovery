//! Windows: permissions and attributes, shadow copies of open files, process checks.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, STILL_ACTIVE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
    DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

const SDDL: &str = "windows.sddl";
const ATTRIBUTES: &str = "windows.attributes";
const KEPT: u32 =
    FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The computer may sleep again once this is dropped.
pub struct Awake(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: the handle belongs to the whole process, not to a thread.
unsafe impl Send for Awake {}
unsafe impl Sync for Awake {}

pub fn stay_awake() -> Awake {
    use windows_sys::Win32::System::{Power, SystemServices, Threading};
    let mut why = wide("cbr is backing up, restoring or checking");
    let context = Threading::REASON_CONTEXT {
        Version: SystemServices::POWER_REQUEST_CONTEXT_VERSION,
        Flags: Threading::POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: Threading::REASON_CONTEXT_0 { SimpleReasonString: why.as_mut_ptr() },
    };
    // SAFETY: `why` outlives the call, which copies it. A handle that was not made only gives an error.
    unsafe {
        let request = Power::PowerCreateRequest(&context);
        if Power::PowerSetRequest(request, Power::PowerRequestSystemRequired) == 0 {
            tracing::warn!("the computer may fall asleep during this job: {}", std::io::Error::last_os_error());
        }
        Awake(request)
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: only this value owns the handle. Closing it also ends the request.
        unsafe { CloseHandle(self.0) };
    }
}

/// The path for system calls, without the 260 character limit.
fn wide_path(path: &Path) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::new();
    if let Some(Component::Prefix(p)) = path.components().next() {
        if matches!(p.kind(), Prefix::Disk(_)) && path.is_absolute() {
            out.extend("\\\\?\\".encode_utf16());
        }
    }
    out.extend(path.as_os_str().encode_wide().map(|c| if c == u16::from(b'/') { u16::from(b'\\') } else { c }));
    out.push(0);
    out
}

/// Owner, group and access list (as SDDL text) and the special attributes of a file.
pub fn read_attributes(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(md) = std::fs::symlink_metadata(path) else { return out };
    if md.file_type().is_symlink() {
        return out; // these calls would describe the target
    }
    let kept = md.file_attributes() & KEPT;
    if kept != 0 {
        out.insert(ATTRIBUTES.into(), hex::encode(kept.to_string()));
    }
    if let Some(sddl) = read_sddl(path) {
        out.insert(SDDL.into(), hex::encode(sddl));
    }
    out
}

fn read_sddl(path: &Path) -> Option<String> {
    let info = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let name = wide_path(path);
    let mut sd = null_mut();
    let mut text: *mut u16 = null_mut();
    let mut len = 0;
    // SAFETY: valid pointers throughout; both results are freed with LocalFree as documented.
    unsafe {
        let rc = GetNamedSecurityInfoW(
            name.as_ptr(), SE_FILE_OBJECT, info, null_mut(), null_mut(), null_mut(), null_mut(), &mut sd,
        );
        if rc != ERROR_SUCCESS {
            return None;
        }
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, info, &mut text, &mut len);
        LocalFree(sd);
        if ok == 0 {
            return None;
        }
        let units = std::slice::from_raw_parts(text, len as usize);
        let s = String::from_utf16_lossy(units);
        LocalFree(text.cast());
        Some(s.trim_end_matches('\0').to_string())
    }
}

/// Set the recorded access list, owner and attributes; returns how many could not be set.
pub fn write_attributes(path: &Path, attributes: &BTreeMap<String, String>) -> u64 {
    let get = |key: &str| {
        let bytes = hex::decode(attributes.get(key)?).ok()?;
        String::from_utf8(bytes).ok()
    };
    let mut failed = 0;
    if let Some(sddl) = get(SDDL) {
        failed += u64::from(!write_sddl(path, &sddl));
    }
    if let Some(bits) = get(ATTRIBUTES).and_then(|v| v.parse::<u32>().ok()) {
        failed += u64::from(!set_attribute_bits(path, bits & KEPT, KEPT));
    }
    failed
}

fn write_sddl(path: &Path, sddl: &str) -> bool {
    let name = wide_path(path);
    let text = wide(sddl);
    let mut sd = null_mut();
    // SAFETY: the owner, group and dacl pointers point into `sd`, which lives until LocalFree.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) == 0 {
            return false;
        }
        let (mut owner, mut group, mut dacl) = (null_mut(), null_mut(), null_mut());
        let (mut present, mut defaulted, mut control, mut revision) = (0, 0, 0, 0);
        GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted);
        GetSecurityDescriptorGroup(sd, &mut group, &mut defaulted);
        GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
        GetSecurityDescriptorControl(sd, &mut control, &mut revision);
        let mut ok = true;
        if present != 0 {
            let inherit = if control & SE_DACL_PROTECTED != 0 {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_DACL_SECURITY_INFORMATION
            };
            ok = SetNamedSecurityInfoW(
                name.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | inherit, null_mut(), null_mut(), dacl, null(),
            ) == ERROR_SUCCESS;
        }
        // Like on Unix, only an administrator can give files to someone else.
        if !owner.is_null() {
            SetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, owner, null_mut(), null(), null());
        }
        if !group.is_null() {
            SetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, GROUP_SECURITY_INFORMATION, null_mut(), group, null(), null());
        }
        LocalFree(sd);
        ok
    }
}

fn set_attribute_bits(path: &Path, bits: u32, mask: u32) -> bool {
    let name = wide_path(path);
    // SAFETY: `name` ends with a zero.
    unsafe {
        let now = GetFileAttributesW(name.as_ptr());
        now != INVALID_FILE_ATTRIBUTES && SetFileAttributesW(name.as_ptr(), (now & !mask) | bits) != 0
    }
}

/// Link to a folder on a local drive. Unlike a symlink, this needs no special rights.
pub fn junction(target: &Path, link: &Path) -> bool {
    let (Some(target), Some(link)) = (target.to_str(), link.to_str()) else { return false };
    let target = target.strip_prefix(r"\\?\").unwrap_or(target);
    if !Path::new(target).is_absolute() || target.starts_with('\\') || [target, link].iter().any(|p| p.contains(['%', '"'])) {
        return false; // cmd would change these
    }
    crate::database::shell_command(&format!("mklink /J \"{link}\" \"{target}\""))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A read-only file cannot be replaced or deleted.
pub fn make_writable(path: &Path) {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_READONLY != 0) {
        set_attribute_bits(path, 0, FILE_ATTRIBUTE_READONLY);
    }
}

/// Free space for the current user.
pub fn free_space(dir: &Path) -> Option<u64> {
    let mut free = 0u64;
    // SAFETY: the path is null-terminated and `free` outlives the call.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide_path(dir).as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// Identifies this Windows installation, in which a process id has a meaning.
pub fn machine_id() -> Option<String> {
    let (key, value) = (wide("SOFTWARE\\Microsoft\\Cryptography"), wide("MachineGuid"));
    let mut buf = [0u16; 64];
    let mut size = std::mem::size_of_val(&buf) as u32;
    // SAFETY: `size` is the size of `buf` in bytes.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY, null_mut(),
            buf.as_mut_ptr().cast(), &mut size,
        )
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..(size as usize / 2).min(buf.len())]);
    Some(format!("windows/{}", text.trim_end_matches('\0')))
}

pub fn process_exists(pid: u32) -> bool {
    // SAFETY: the handle is closed again. Only "no such process" counts as gone.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return std::io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32);
        }
        // A process that has ended can still be opened while someone else holds a handle.
        let mut code = 0;
        let ended = GetExitCodeProcess(handle, &mut code) != 0 && code != STILL_ACTIVE as u32;
        CloseHandle(handle);
        !ended
    }
}

fn powershell(script: &str) -> Result<String> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let exe = Path::new(&root).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let out = Command::new(&exe)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("starting {}", exe.display()))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        bail!("{}", if text.is_empty() { String::from_utf8_lossy(&out.stderr).trim().to_string() } else { text });
    }
    Ok(text)
}

/// A frozen view of a drive (Volume Shadow Copy Service), in which open files can be read.
pub struct ShadowCopy {
    id: String,
    /// Where the content of the drive is found.
    root: String,
}

impl ShadowCopy {
    /// `drive` is a letter.
    fn create(drive: char) -> Result<ShadowCopy> {
        let script = format!(
            "$ErrorActionPreference='Stop'; try {{ \
             $r = Invoke-CimMethod -ClassName Win32_ShadowCopy -MethodName Create -Arguments @{{Volume='{drive}:\\'; Context='ClientAccessible'}}; \
             if ($r.ReturnValue -ne 0) {{ throw \"error code $($r.ReturnValue)\" }}; \
             $s = Get-CimInstance Win32_ShadowCopy -Filter \"ID='$($r.ShadowID)'\"; \
             \"$($s.ID)|$($s.DeviceObject)\" }} catch {{ \"$_\"; exit 1 }}"
        );
        let out = powershell(&script).with_context(|| {
            format!("cannot make a shadow copy of drive {drive}: (cbr must run as administrator; `vss = false` turns this off)")
        })?;
        let (id, root) = out.split_once('|').with_context(|| format!("unexpected answer: {out}"))?;
        tracing::info!("reading drive {drive}: from a shadow copy");
        Ok(ShadowCopy { id: id.to_string(), root: root.to_string() })
    }
}

impl Drop for ShadowCopy {
    fn drop(&mut self) {
        let script = format!("Get-CimInstance Win32_ShadowCopy -Filter \"ID='{}'\" | Remove-CimInstance", self.id);
        if let Err(e) = powershell(&script) {
            tracing::warn!("cannot delete the shadow copy {}: {e:#}", self.id);
        }
    }
}

/// Make shadow copies of all drives in `paths`. Returns where to read each path instead.
pub fn shadow_paths(paths: &[PathBuf]) -> Result<(Vec<PathBuf>, Vec<ShadowCopy>)> {
    let mut copies: BTreeMap<char, ShadowCopy> = BTreeMap::new();
    let mut out = Vec::new();
    for path in paths {
        let drive = match path.components().next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => char::from(d).to_ascii_uppercase(),
                _ => bail!("{}: shadow copies work only for local drives (set `vss = false`)", path.display()),
            },
            _ => bail!("{} has no drive letter", path.display()),
        };
        if let std::collections::btree_map::Entry::Vacant(e) = copies.entry(drive) {
            e.insert(ShadowCopy::create(drive)?);
        }
        let rest: PathBuf = path.components().skip(2).collect(); // drive and root
        out.push(PathBuf::from(format!("{}\\", copies[&drive].root)).join(rest));
    }
    Ok((out, copies.into_values().collect()))
}

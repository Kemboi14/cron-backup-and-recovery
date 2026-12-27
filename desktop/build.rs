fn main() {
    println!("cargo:rerun-if-changed=icons");
    #[cfg(windows)]
    icon();
    // Cross-compiling: `cfg` above speaks of the computer that builds.
    #[cfg(not(windows))]
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        cross_icon();
    }
}

#[cfg(windows)]
fn icon() {
    let mut r = winresource::WindowsResource::new();
    r.set_icon("icons/cbr.ico").set("ProductName", "Cron Backup and Recovery").set("FileDescription", "Cron Backup and Recovery");
    r.compile().expect("adding the icon");
}

/// With the resource compiler of MinGW, if there is one: only the icon depends on it.
#[cfg(not(windows))]
fn cross_icon() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out.join("icon.rc"), "1 ICON \"icons/cbr.ico\"\n").unwrap();
    let done = std::process::Command::new("x86_64-w64-mingw32-windres").arg(out.join("icon.rc")).arg("-O").arg("coff").arg("-o").arg(out.join("icon.o")).status();
    if done.is_ok_and(|s| s.success()) {
        println!("cargo:rustc-link-arg-bins={}", out.join("icon.o").display());
    }
}

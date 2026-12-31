//! `cbr dotfiles`: a job for the settings that programs keep in dot files of a home folder, and for
//! the list of installed programs. With both, a new computer can be set up like the old one.

use std::path::{Path, PathBuf};

pub const JOB: &str = "dotfiles";

/// Large things that programs download or build again by themselves.
const AGAIN: [&str; 34] = [
    ".cache", ".Trash", ".cargo/registry", ".cargo/git", ".rustup", ".npm", ".nvm", ".bun", ".deno", ".pnpm-store", ".yarn",
    ".gradle", ".m2/repository", ".ivy2", ".nuget/packages", ".pyenv", ".rbenv", ".conda", ".android/avd", ".ollama/models",
    ".docker/desktop", ".vagrant.d/boxes", ".vscode/extensions", ".vscode-server", ".cursor/extensions", ".wine", ".steam",
    ".local/share/Trash", ".local/share/Steam", ".local/share/containers", ".local/share/flatpak", ".local/share/pnpm",
    ".local/lib", ".local/state",
];
/// The same, wherever they are.
const CACHES: [&str; 8] = ["node_modules", "Cache", "CachedData", "Code Cache", "GPUCache", "cache2", "Crash Reports", "*.sock"];

/// Make a path a pattern that means only this path.
pub(crate) fn literal(path: &Path) -> String {
    let path = path.to_string_lossy();
    let path = if cfg!(windows) { path.replace('\\', "/") } else { path.into_owned() };
    path.trim_end_matches('/').chars().map(|c| if "*?[]{}\\".contains(c) { format!("[{c}]") } else { c.into() }).collect()
}

/// Everything in the home folder but dot files, and dot files that are not worth a backup. Dot
/// files that come later are in the backup without another word.
pub fn exclude(home: &Path) -> Vec<String> {
    let home = literal(home);
    let mut out = vec![format!("{home}/[!.]*")];
    out.extend(AGAIN.iter().map(|p| format!("{home}/{p}")));
    out.extend(CACHES.map(String::from));
    out
}

/// Prints the programs that people installed themselves, by the tool that installs them again.
/// `user`: the owner of the home folder, if cbr runs as root.
pub fn list_programs(user: Option<&str>) -> String {
    if cfg!(windows) {
        // Without quotes, which `cmd` would change. A computer without one of these places is no error.
        let keys = r"HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*,HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*,HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*";
        return format!("powershell -NoProfile -Command Get-ItemProperty {keys} -ErrorAction Ignore ^| Where-Object DisplayName ^| Sort-Object DisplayName -Unique ^| ForEach-Object DisplayName; exit 0");
    }
    // Homebrew refuses to run as root, and Flatpak and editors have lists for each person.
    let own = user.map(|u| format!("sudo -n -H -u '{u}' ")).unwrap_or_default();
    let tools = [
        ("apt-mark", "apt install", "apt-mark showmanual"),
        ("dnf", "dnf install", r"dnf -q repoquery --userinstalled --qf '%{name}\n'"),
        // Red Hat 7 has no dnf, and does not say what people chose. Newer systems have both names.
        ("yum", "yum install", "command -v dnf >/dev/null || rpm -qa --qf '%{NAME}\\n' | sort -u"),
        // It notes what came along with something else. Asking zypper itself fails while another one runs.
        ("zypper", "zypper install", "auto=/var/lib/zypp/AutoInstalled; [ -r $auto ] || auto=/dev/null; rpm -qa --qf '%{NAME}\\n' | sort -u | grep -vxFf $auto"),
        ("pacman", "pacman -S", "pacman -Qqe"),
        ("apk", "apk add", "cat /etc/apk/world"),
        ("snap", "snap install", "snap list"),
        ("flatpak", "flatpak install", &format!("{own}flatpak list --app --columns=application")),
        ("brew", "brew install", &format!("{own}brew leaves")),
        ("brew", "brew install --cask", &format!("{own}brew list --cask -1")),
        ("code", "code --install-extension", &format!("{own}code --list-extensions")),
    ];
    // The first line is always there, because an empty list would count as a failed backup.
    let mut script = String::from("PATH=\"$PATH:/opt/homebrew/bin:/usr/local/bin\"\necho 'Programs, by what installs them again'\n");
    for (tool, install, list) in tools {
        // A tool that fails must not end the backup.
        // In braces, or a list with a pipe would have its last part read from /dev/null.
        script += &format!("if command -v {tool} >/dev/null 2>&1; then echo '# {install}'; {{ {list}; }} </dev/null 2>/dev/null; echo; fi\n");
    }
    script + "true\n"
}

/// The home folder to use, and its owner if that is not the one who runs cbr.
pub fn home(given: Option<PathBuf>) -> Option<(PathBuf, Option<String>)> {
    // With `sudo cbr dotfiles`, people mean their own files and not those of root.
    let owner = std::env::var("SUDO_USER").ok().filter(|u| u != "root" && u.chars().all(|c| c.is_alphanumeric() || "._-".contains(c)));
    if let Some(home) = given {
        return Some((home, owner));
    }
    if let Some(user) = owner {
        return Some((crate::database::home_of(&user)?.into(), Some(user)));
    }
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| (h.into(), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn lists_what_comes_through_a_pipe() {
        let pretend = "zypper() { :; }\nrpm() { printf 'cbr-b\\ncbr-a\\ncbr-b\\n'; }\n";
        let out = crate::database::shell_command(&format!("{pretend}{}", list_programs(None))).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("# zypper install\ncbr-a\ncbr-b\n\n"), "{text}");
    }

    #[test]
    fn keeps_dot_files_and_nothing_else() {
        let home = Path::new(if cfg!(windows) { r"C:\Users\a [b]" } else { "/home/a [b]" });
        let set = crate::backup::build_globset(&exclude(home)).unwrap();
        let out = |p: &str| {
            let path = home.join(p);
            set.is_match(&path) || path.file_name().is_some_and(|n| set.is_match(n))
        };
        for kept in ["", ".bashrc", ".config", ".config/nvim/init.lua", ".ssh/config", ".local/share/fonts/a.ttf", ".cargo/config.toml", ".vscode/argv.json"] {
            assert!(!out(kept), "{kept}");
        }
        for left_out in ["Documents", "file.txt", ".cache", ".cargo/registry", ".rustup", ".config/Code/Cache", ".config/x/node_modules"] {
            assert!(out(left_out), "{left_out}");
        }
    }

    #[test]
    fn the_list_of_programs_works_here() {
        let out = crate::database::shell_command(&list_programs(None)).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        if cfg!(windows) {
            assert!(!out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        }
    }
}

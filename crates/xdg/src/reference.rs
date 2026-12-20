//! Search paths for spelling dictionaries and PCI names, and bounded text reads.
//! Icon themes have their own search order.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Shared data in preference order. A privileged process never consults
/// the caller's data directories, even when it inherited the environment.
pub fn directories() -> Vec<PathBuf> {
    directories_for(privileged(), |key| std::env::var_os(key))
}

/// Keep separate PCI name caches across a change of privilege.
pub fn privileged() -> bool {
    // SAFETY: these calls take no arguments and return user IDs.
    unsafe { libc::geteuid() == 0 || libc::getuid() != libc::geteuid() }
}

fn directories_for(privileged: bool, var: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut add = |path: PathBuf| {
        if path.is_absolute() && !roots.contains(&path) {
            roots.push(path);
        }
    };
    let defaults = "/usr/local/share:/usr/share";
    if privileged {
        for path in ["/usr/local/share", "/usr/share", "/run/current-system/sw/share"] {
            add(path.into());
        }
    } else {
        if let Some(home) = var("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".local/share"))) {
            add(home);
        }
        let dirs = var("XDG_DATA_DIRS").filter(|v| !v.is_empty()).unwrap_or_else(|| defaults.into());
        for path in std::env::split_paths(&dirs) {
            add(path);
        }
        add("/var/lib/flatpak/exports/share".into());
        add("/usr/share".into());
    }
    roots
}

/// Read bounded UTF-8 text, following symlinks to regular files.
/// O_PATH pins the inode without starting a device or waiting for a FIFO.
pub fn read_text(path: &Path, limit: u64) -> Option<String> {
    let pinned = OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(path).ok()?;
    let meta = pinned.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/self/fd/{}", pinned.as_raw_fd())).ok()?;
    drop(pinned);
    let mut text = String::new();
    file.take(limit.saturating_add(1)).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_link_must_lead_to_a_bounded_regular_file() {
        let tmp = crate::test_dir::new("reference-");
        let file = tmp.path().join("pci.ids");
        let link = tmp.path().join("profile");
        std::fs::write(&file, "data").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(read_text(&link, 4).as_deref(), Some("data"));
        assert!(read_text(&link, 3).is_none());
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/dev/null", &file).unwrap();
        assert!(read_text(&link, 4).is_none());
        assert!(read_text(tmp.path(), 4096).is_none());
    }

    #[test]
    fn a_system_lookup_ignores_the_callers_data() {
        let tmp = crate::test_dir::new("reference-");
        let home = tmp.path().join("user");
        let profile = tmp.path().join("profile");
        let env = |key: &str| match key {
            "XDG_DATA_HOME" => Some(home.clone().into_os_string()),
            "XDG_DATA_DIRS" => Some(std::env::join_paths([Path::new("relative"), &profile, &home, &profile]).unwrap()),
            _ => None,
        };
        let user = directories_for(false, env);
        assert_eq!(user, [home, profile, "/var/lib/flatpak/exports/share".into(), "/usr/share".into()]);
        let defaults = directories_for(false, |key| Some(if key == "HOME" { tmp.path().into() } else { OsString::new() }));
        assert_eq!(&defaults[..3], [tmp.path().join(".local/share"), "/usr/local/share".into(), "/usr/share".into()]);
        let system = directories_for(true, |_| panic!("privileged lookup consulted the environment"));
        assert_eq!(system, ["/usr/local/share", "/usr/share", "/run/current-system/sw/share"].map(PathBuf::from));
    }
}

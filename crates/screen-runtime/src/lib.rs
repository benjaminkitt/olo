//! Both Armada and its host helper run the same screen tools. A desktop
//! installation may supply them, but only the separate bundle belongs to
//! the host installer.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// The programs to check in a shared desktop bin directory.
pub const PROGRAMS: &[&str] = &["olo-screen", "olo-session", "olo-app-server", "olo-chrome"];

/// Default destination of a host install.
pub fn managed_prefix(home: &Path) -> PathBuf {
    home.join(".local/share/olo/desktop")
}

/// A local desktop is a read-only source of programs on a fresh host.
/// Leave explicit, broken and partially installed bundles to their owner.
/// Callers must also check the screen tool's support for per-agent state.
pub fn desktop(home: &Path, managed: &Path) -> Option<PathBuf> {
    if !home.is_absolute() || managed != managed_prefix(home) || !managed.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return None;
    }
    let local = home.join(".local");
    let version = local.join("share/olo/version").symlink_metadata().ok()?;
    if !version.is_file() || version.len() == 0 {
        return None;
    }
    let bin = local.join("bin");
    for program in PROGRAMS {
        let file = bin.join(program).symlink_metadata().ok()?;
        if !file.is_file() || file.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(local)
}

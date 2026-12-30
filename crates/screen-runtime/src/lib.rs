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

/// Check for the desktop's version before watching its programs.
/// Leave explicit, broken and partially installed bundles to their owner.
pub fn desktop_with_version(home: &Path, managed: &Path) -> Option<PathBuf> {
    if !home.is_absolute() || managed != managed_prefix(home) || !managed.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return None;
    }
    let local = home.join(".local");
    let version = local.join("share/olo/version").symlink_metadata().ok()?;
    if !version.is_file() || version.len() == 0 {
        return None;
    }
    Some(local)
}

/// A local desktop is a read-only source of programs on a fresh host.
/// Callers must also check the screen tool's support for per-agent state.
pub fn desktop(home: &Path, managed: &Path) -> Option<PathBuf> {
    let local = desktop_with_version(home, managed)?;
    let bin = local.join("bin");
    for program in PROGRAMS {
        let file = bin.join(program).symlink_metadata().ok()?;
        if !file.is_file() || file.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(local)
}

/// Find the markers a caller needs in a screen tool. A debug build can
/// be hundreds of megabytes. Stop once every marker has been found.
pub fn program_markers(file: &std::fs::File, ranges: &[(u64, u64)], needles: &[&[u8]]) -> std::io::Result<Vec<bool>> {
    use std::os::unix::fs::FileExt as _;
    let overlap = needles.iter().map(|n| n.len()).max().unwrap_or(0).saturating_sub(1);
    let mut found = vec![false; needles.len()];
    let finders: Vec<_> = needles.iter().map(|needle| memchr::memmem::Finder::new(*needle)).collect();
    let mut buf = vec![0u8; 64 * 1024 + overlap];
    for &(start, len) in ranges {
        let mut pos = 0u64;
        let mut carry = 0usize;
        while pos < len {
            let chunk = (len - pos).min(64 * 1024) as usize;
            file.read_exact_at(&mut buf[carry..carry + chunk], start.saturating_add(pos))?;
            let hay = &buf[..carry + chunk];
            for (i, finder) in finders.iter().enumerate() {
                if !found[i] && finder.find(hay).is_some() {
                    found[i] = true;
                }
            }
            if found.iter().all(|&f| f) {
                return Ok(found);
            }
            let keep = (carry + chunk).min(overlap);
            buf.copy_within(carry + chunk - keep..carry + chunk, 0);
            carry = keep;
            pos += chunk as u64;
        }
    }
    Ok(found)
}

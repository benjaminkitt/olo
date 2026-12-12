//! Private scratch for tests and benchmarks.

use std::{
    fs::Permissions,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
fn on_disk(path: &Path) -> bool {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    const RAMFS_MAGIC: u32 = 0x8584_58f6; // linux/magic.h
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else { return false };
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: name is terminated and statfs fills info on success.
    unsafe {
        if libc::statfs(name.as_ptr(), info.as_mut_ptr()) != 0 {
            return false;
        }
        let kind = info.assume_init().f_type;
        kind != libc::TMPFS_MAGIC && kind as u32 != RAMFS_MAGIC
    }
}

pub fn root() -> PathBuf {
    let parent = std::env::var_os("TMPDIR").map(PathBuf::from).filter(|p| p.is_absolute()).and_then(|p| p.canonicalize().ok()).filter(|p| p.is_dir() && !p.starts_with("/tmp"));
    #[cfg(target_os = "linux")]
    let parent = parent.filter(|p| on_disk(p));
    parent.unwrap_or_else(|| PathBuf::from("/var/tmp"))
}

pub fn new(prefix: &str) -> tempfile::TempDir {
    with_limit(prefix, usize::MAX)
}

/// Leave room for the socket name on filesystems with long paths.
pub fn with_limit(prefix: &str, max_path_bytes: usize) -> tempfile::TempDir {
    const RANDOM_BYTES: usize = 6;
    let mut base = root();
    if base.as_os_str().len() + 1 + prefix.len() + RANDOM_BYTES > max_path_bytes {
        base = PathBuf::from("/var/tmp");
    }
    let dir = create(&base, prefix, RANDOM_BYTES);
    assert!(dir.path().as_os_str().len() <= max_path_bytes, "too long for sockets: {}", dir.path().display());
    dir
}

pub fn create(base: &Path, prefix: &str, random_bytes: usize) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).rand_bytes(random_bytes).permissions(Permissions::from_mode(0o700)).tempdir_in(base).unwrap()
}

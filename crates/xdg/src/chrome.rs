//! Chrome launchers shared by Preferences and olo-chrome.

use std::{ffi::CString, os::unix::ffi::OsStrExt as _, path::PathBuf};

pub const SYSTEM: &str = "/opt/google/chrome/google-chrome";

pub fn root() -> PathBuf {
    crate::data_dir().join("chrome")
}

/// `path`, if it is a regular file this user may run. The mode's bits
/// don't say that: the owner of a file of mode 0655 can't run it.
pub fn runnable(path: PathBuf) -> Option<PathBuf> {
    let name = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let may_run = unsafe { libc::access(name.as_ptr(), libc::X_OK) } == 0;
    (may_run && std::fs::metadata(&path).is_ok_and(|m| m.is_file())).then_some(path)
}

//! What a test has happen right before the host's disk is changed or written through:
//! another program's act there, or a failure of the disk. Built for tests alone.

use std::ffi::{CStr, OsStr};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use super::DiskCall;

type Act = Box<dyn FnMut(DiskCall, &Path) -> io::Result<()> + Send>;
static WATCHED: Mutex<Vec<(PathBuf, Arc<Mutex<Act>>)>> = Mutex::new(Vec::new());

/// `act` asked before each such call under a folder, until this is dropped.
pub(crate) struct Watched(PathBuf);

pub(crate) fn watch(under: &Path, act: impl FnMut(DiskCall, &Path) -> io::Result<()> + Send + 'static) -> Watched {
    let under = under.canonicalize().unwrap();
    WATCHED.lock().unwrap_or_else(PoisonError::into_inner).push((under.clone(), Arc::new(Mutex::new(Box::new(act)))));
    Watched(under)
}

impl Drop for Watched {
    fn drop(&mut self) {
        WATCHED.lock().unwrap_or_else(PoisonError::into_inner).retain(|(under, _)| *under != self.0);
    }
}

/// `call` is about to be made on `name` in folder `dir` (or on `dir`, with no name).
pub(super) fn before(call: DiskCall, dir: &impl AsRawFd, name: &CStr) -> io::Result<()> {
    let Ok(mut path) = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())) else { return Ok(()) };
    if !name.is_empty() {
        path.push(OsStr::from_bytes(name.to_bytes()));
    }
    let act = WATCHED.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|(under, _)| path.starts_with(under)).map(|(_, act)| act.clone());
    // (What the act itself changes isn't asked about again.)
    let Some(act) = act else { return Ok(()) };
    let Ok(mut act) = act.try_lock() else { return Ok(()) };
    act(call, &path)
}

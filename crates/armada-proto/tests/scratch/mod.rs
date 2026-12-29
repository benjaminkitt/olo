//! Private folders for Armada's tests. Two runners can have the same PID.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) const RANDOM_BYTES: usize = 12;

// Armada needs the shared parent and creator, with a different socket budget per test.
#[allow(dead_code)]
#[path = "../../../../tools/dev/test_dir.rs"]
mod disk;
pub(crate) use disk::root;

pub(crate) struct TestDir(Arc<Folder>);

struct Folder {
    path: PathBuf,
    keep: AtomicBool,
}

impl TestDir {
    pub(crate) fn at(path: PathBuf) -> Self {
        Self(Arc::new(Folder { path, keep: AtomicBool::new(false) }))
    }

    /// Keep the folder for a worker. Existing calls to clone() copy only the path.
    #[allow(dead_code)] // Only Armada Core shares its guard with an engine.
    pub(crate) fn hold(&self) -> Self {
        Self(Arc::clone(&self.0))
    }

    /// Reserve room for sockets before creating the directory. The caller
    /// gives the longest path the directory itself can have, in bytes.
    pub(crate) fn make(prefix: &str, tag: &str, limit: usize, parent: Option<OsString>) -> Self {
        let max_parent = limit - 1 - prefix.len() - RANDOM_BYTES;
        let base = if let Some(override_dir) = parent.filter(|p| !p.is_empty()) {
            fs::create_dir_all(&override_dir).unwrap();
            let base = PathBuf::from(override_dir).canonicalize().unwrap();
            let len = base.as_os_str().len();
            assert!(len <= max_parent, "OLO_ARMADAD_TEST_TMPDIR is {len} bytes long. Use at most {max_parent} bytes to leave room for this test's sockets.");
            base
        } else {
            let base = root();
            // (Tests give the daemon paths under it as text.)
            if base.as_os_str().len() <= max_parent && base.to_str().is_some() { base } else { PathBuf::from("/var/tmp") }
        };
        // Drop the descriptive tag before giving up space for the random name.
        let tag = if base.as_os_str().len() + tag.len() <= max_parent { tag } else { "" };
        let dir = disk::create(&base, &format!("{prefix}{tag}"), RANDOM_BYTES);
        assert!(dir.path().as_os_str().len() <= limit, "too long for sockets: {}", dir.path().display());
        // TestDir owns cleanup, including the option to keep a failed test's files.
        Self::at(dir.keep())
    }
}

impl std::ops::Deref for TestDir {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0.path
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::thread::panicking() && std::env::var_os("OLO_KEEP_TEST_DIRS").is_some_and(|v| v == "1") && !self.0.keep.swap(true, Ordering::Relaxed) {
            eprintln!("kept {} (OLO_KEEP_TEST_DIRS=1)", self.display());
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if !self.keep.load(Ordering::Relaxed) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

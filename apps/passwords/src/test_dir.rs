//! Keep a failed test's folder only when the caller asks to inspect it.

use std::path::Path;

#[path = "../../../tools/dev/test_dir.rs"]
mod scratch;

pub(crate) struct TestDir(tempfile::TempDir);

impl TestDir {
    pub(crate) fn new(kind: &str) -> Self {
        Self(scratch::new(kind))
    }
}

impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::thread::panicking() && std::env::var_os("OLO_KEEP_TEST_DIRS").is_some_and(|v| v == "1") {
            self.0.disable_cleanup(true);
            eprintln!("kept {} (OLO_KEEP_TEST_DIRS=1)", self.display());
        }
    }
}

//! Private folders for the helper's tests. The relay passes paths through
//! JSON, shell scripts and tab-separated records.

use std::path::{Path, PathBuf};

#[allow(dead_code)]
#[path = "../../../../tools/dev/test_dir.rs"]
mod test_dir;

pub fn new(tag: &str) -> (tempfile::TempDir, PathBuf) {
    // Leave room for the longest screen relay socket.
    const LIMIT: usize = 107 - "/run/.backend-4294967295-18446744073709551615.sock".len();
    let prefix = format!("rx-{}-", tag.chars().filter(char::is_ascii_alphanumeric).take(10).collect::<String>());
    let fits = |path: &Path| path.as_os_str().len() <= LIMIT && path.as_os_str().as_encoded_bytes().iter().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b));
    let own = if let Some(root) = std::env::var_os("OLO_REX_TEST_DIR") {
        let root = std::fs::canonicalize(root).expect("OLO_REX_TEST_DIR must name an existing folder");
        let folder = test_dir::create(&root, "r-", 6);
        assert!(fits(folder.path()), "OLO_REX_TEST_DIR needs a short path usable in scripts and socket names");
        folder
    } else {
        let folder = test_dir::with_limit(&prefix, LIMIT);
        if fits(folder.path()) { folder } else { test_dir::create(Path::new("/var/tmp"), &prefix, 6) }
    };
    let path = own.path().to_owned();
    (own, path)
}

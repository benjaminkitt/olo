//! Live tests can use helpers built in a separate target directory.

use std::path::{Path, PathBuf};

pub fn target() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("OLO_LIVE_TARGET")?);
    assert!(root.is_absolute(), "OLO_LIVE_TARGET needs an absolute path, got {root:?}");
    Some(root)
}

fn staged() -> Option<PathBuf> {
    std::env::var_os("OLO_TEST_BIN_DIR").map(PathBuf::from)
}

/// A staged suite includes the program under test. A live helper build
/// can contain only its companions, so keep Cargo's path for the program.
#[allow(dead_code)]
pub fn program(cargo: impl AsRef<Path>) -> PathBuf {
    let cargo = cargo.as_ref();
    staged().map_or_else(|| cargo.to_owned(), |dir| dir.join(cargo.file_name().unwrap()))
}

#[allow(dead_code)]
pub fn helper(name: &str) -> Option<PathBuf> {
    target().map(|root| root.join("debug")).or_else(staged).map(|dir| dir.join(name))
}

#[allow(dead_code)]
pub fn sibling(program: &Path, name: &str) -> PathBuf {
    helper(name).unwrap_or_else(|| program.with_file_name(name))
}

/// Private desktop fixtures run their helpers from a debug directory.
/// Without a separate helper build, use the target Cargo reported.
#[allow(dead_code)]
pub fn desktop_target() -> PathBuf {
    target()
        .or_else(|| staged().filter(|dir| dir.ends_with("debug")).and_then(|dir| dir.parent().map(Path::to_owned)))
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"))
}

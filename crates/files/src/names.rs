//! The name an item gets where its own is taken: a copy's ("notes
//! copy.txt"), and the free one of a folder ([`crate::trash::unique`]:
//! "New Folder 2").

use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt as _, OsStringExt as _},
    path::{Path, PathBuf},
};

use crate::trash::unique;

/// Where a copy of `from` dropped into `dir` goes: its own name, or
/// "name copy" when copying into the folder it is already in.
pub fn copy_target(from: &Path, dir: &Path) -> PathBuf {
    let name = from.file_name().unwrap_or_default();
    if from.parent() == Some(dir) { unique(dir, OsString::from_vec(copy_bytes(name.as_bytes()))) } else { unique(dir, name) }
}

/// "notes copy.txt" for "notes.txt"; copying a copy gives "notes copy.txt"
/// again (made unique as "notes copy 2.txt"), never "notes copy copy.txt".
pub fn copy_name(name: &str) -> String {
    String::from_utf8(copy_bytes(name.as_bytes())).expect("only ASCII suffixes change")
}

fn copy_bytes(name: &[u8]) -> Vec<u8> {
    let (stem, ext) = crate::trash::split(name);
    let base = &stem[..stem.iter().rposition(|b| !b.is_ascii_digit()).map_or(0, |i| i + 1)];
    let base = base.strip_suffix(b" copy ").or_else(|| stem.strip_suffix(b" copy")).unwrap_or(stem);
    [base, b" copy", ext].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_names() {
        assert_eq!(copy_name("notes.txt"), "notes copy.txt");
        assert_eq!(copy_name("notes copy.txt"), "notes copy.txt");
        assert_eq!(copy_name("notes copy 12.txt"), "notes copy.txt");
        assert_eq!(copy_name("photo 3.png"), "photo 3 copy.png");
        assert_eq!(copy_name("2024"), "2024 copy");
        assert_eq!(copy_name(".bashrc"), ".bashrc copy");
    }
}

//! Go to File or Folder (Go menu, ⇧⌘G, as Finder's Go to Folder): the
//! kit's window (`olo_kit::go_to`, which the file panels open too), with
//! Tracker's own names in its list (its icons, a backed-up file's mark, a
//! link's slant). Go: a folder opens, a file shows selected in its
//! folder's window.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use olo_kit::{Painter, WindowHandle, go_to, widgets::list::Cell};

use crate::{
    FolderAsk, ask,
    folder::name_cell,
    fs::{self, Entry},
};

pub use go_to::parse;

/// A folder's names as Tracker shows them.
pub struct Names;

impl go_to::Names for Names {
    type Entry = Entry;

    fn list(dir: &Path) -> Vec<Entry> {
        // Folders, then files, each by name, as its folder windows list
        // them ("Shot 2" before "Shot 10"): they came in the order the
        // disk gave them, which nobody can scan (`/etc`'s 194 names: QA 002).
        let mut names = fs::list(dir, true).unwrap_or_default();
        names.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| olo_kit_base::files::natural_cmp(&a.name, &b.name)));
        names
    }

    fn name(e: &Entry) -> &str {
        &e.name
    }

    fn raw_name(e: &Entry) -> &OsStr {
        if !olo_kit_base::tracker::RexPath::is_remote_path(&e.path)
            && let Some(name) = e.path.file_name()
        {
            return name;
        }
        OsStr::new(&e.name)
    }

    fn is_dir(e: &Entry) -> bool {
        e.is_dir
    }

    fn cell(cell: &mut Cell, g: &mut Painter, e: &Entry) {
        name_cell(cell, g, e, true);
    }

    fn key(e: &Entry) -> u64 {
        crate::folder::row_key(e)
    }
}

pub type GoToWin = go_to::GoTo<Names>;

/// Opens it, for the window whose folder is `base`.
pub fn open(base: PathBuf) -> WindowHandle<GoToWin> {
    go_to::open::<Names>(base, String::new(), |path| ask(FolderAsk::Reveal(path, false)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::go_to::Names as _;

    #[test]
    fn a_tracker_completion_keeps_the_raw_name_behind_its_single_line_label() {
        use std::os::unix::ffi::OsStrExt as _;

        let scratch = crate::test_dir::new("goto-raw-label-");
        let raw = OsStr::from_bytes(b"Draft-\xff\r\npage.txt");
        std::fs::write(scratch.path().join(raw), "file").unwrap();
        let entries = Names::list(scratch.path());
        let [entry] = entries.as_slice() else { panic!("expected the file in the completion list") };
        assert_eq!(Names::raw_name(entry), raw);
        assert_eq!(entry.shown().name.as_ref(), "Draft-\u{fffd} page.txt");
    }

    /// The names Go to File or Folder offers for a folder come by name, as
    /// a person scans them, whatever order the disk keeps them in (they
    /// came as `ls -U` gives them: QA 002).
    #[test]
    fn a_folders_names_are_offered_by_name() {
        let scratch = crate::test_dir::new("goto-");
        let dir = scratch.path();
        for name in ["note.txt", "readme.md", "Shot 10.png", "work", "Shot 2.png", "desktop.png", "a folder"] {
            if matches!(name, "a folder" | "work") { std::fs::create_dir(dir.join(name)).unwrap() } else { std::fs::write(dir.join(name), "x").unwrap() }
        }
        let offered: Vec<String> = Names::list(dir).into_iter().map(|e| e.name.to_string()).collect();
        assert_eq!(offered, ["a folder", "work", "desktop.png", "note.txt", "readme.md", "Shot 2.png", "Shot 10.png"]);
    }
}

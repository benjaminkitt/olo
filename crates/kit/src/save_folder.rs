//! Where an app saves documents that never had a file: its own folder
//! (Documents, for most), or the one the person chose for it in
//! Preferences. Save All puts new documents there under their windows'
//! names, and the app's Save panel opens there. Also what names a new
//! document and its new file, and the note that says where Save All put
//! the files it made.
//!
//! The choice is one entry in the desktop's settings
//! (`Settings::save_folders`), keyed by the app's desktop entry. A chosen
//! folder that can't be used is never made again: the app's own folder
//! stands in, and [`SaveFolder::missing`] says so for the question and
//! for Preferences to report.
//!
//! BeOS's StyledEdit opened its Save panel wherever the last one was
//! left. Olo keeps that for a document that has a file, and gives new
//! documents one known place.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    io,
    os::unix::ffi::{OsStrExt as _, OsStringExt as _},
    path::{Path, PathBuf},
};

use olo_kit_base::{
    notify::{self, Note},
    places,
};
use olo_protocol::Settings;

use crate::{
    SharedString,
    widgets::MenuField,
    words::{count, of_text, tr},
};

/// The folder an app's new documents go to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFolder {
    /// The folder to use.
    pub dir: PathBuf,
    /// The folder the person chose, where it can't be used (gone, not a
    /// folder, or not a whole path) and `dir` is the app's own instead.
    pub missing: Option<PathBuf>,
}

/// The folder the person chose for the app with desktop entry `entry`,
/// as the settings hold it: there or not.
pub fn chosen(settings: &Settings, entry: &str) -> Option<PathBuf> {
    settings.save_folders.as_ref()?.get(entry).filter(|folder| !folder.is_empty()).map(PathBuf::from)
}

/// Where the app's new documents go: its chosen folder, or `own` where
/// there is none or it can't be used. Looks at the disk: call it from a
/// worker, never a window's looper.
pub fn resolve(settings: &Settings, entry: &str, own: &Path) -> SaveFolder {
    match chosen(settings, entry) {
        Some(folder) if usable(&folder) => SaveFolder { dir: folder, missing: None },
        missing => SaveFolder { dir: own.to_owned(), missing },
    }
}

/// Whether a chosen folder can be saved to: a whole path to a folder
/// that is there. Anything else counts as missing. Looks at the disk.
pub fn usable(folder: &Path) -> bool {
    folder.is_absolute() && folder.is_dir()
}

/// Sets the app's folder in `settings`, or (None) removes its entry, so
/// the app's own folder is used. Other apps' entries stay. The settings
/// are text, so a folder whose path isn't UTF-8 can't be kept: it is
/// refused, the settings stay as they were, and the answer is false.
/// (Kept as text with its bytes replaced, it would name another folder.)
pub fn choose(settings: &mut Settings, entry: &str, folder: Option<&Path>) -> bool {
    match folder {
        Some(folder) => {
            let Some(path) = folder.to_str() else { return false };
            settings.save_folders.get_or_insert_default().insert(entry.to_owned(), path.to_owned());
        }
        // (With no map there is no entry to remove. One sent empty
        // clears every app's, so none is made here.)
        None => {
            if let Some(folders) = settings.save_folders.as_mut() {
                folders.remove(entry);
            }
        }
    }
    true
}

/// The Documents folder for new files. Without `user-dirs.dirs`, use
/// ~/Documents if it exists. An explicit choice to turn Documents off
/// still means Home. Call this from a worker.
pub fn documents() -> PathBuf {
    let Some(home) = olo_xdg::home_dir() else { return PathBuf::from("/") };
    let Some(config) = olo_xdg::user_config_home() else { return home };
    if std::fs::symlink_metadata(config.join("user-dirs.dirs")).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        let documents = home.join("Documents");
        if documents.is_dir() {
            return documents;
        }
    }
    olo_xdg::user_dir_in("DOCUMENTS", &home, &config).unwrap_or(home)
}

/// The usual folders (Home, Desktop, Documents and the rest that are
/// there) as Tracker and the file panels name them, read once. A window's
/// looper names a folder with [`Usual::name`] and fills a [`FolderMenu`]
/// from them without looking at the disk again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usual(Vec<(String, PathBuf)>);

impl Usual {
    /// Reads them ([`places::labelled`]): one folder two of them name
    /// (Pictures kept in Documents) is there under each. Looks at the
    /// disk: call it from a worker.
    pub fn read() -> Usual {
        Usual(places::labelled())
    }

    /// A folder's or a file's name as Tracker and the file panels say it:
    /// “Home”, “Documents” and the other usual folders in the person's
    /// language, anything else by its own name, on one line
    /// ([`crate::style::one_line`]: it is drawn as a label).
    pub fn name(&self, dir: &Path) -> String {
        match self.0.iter().find(|(_, usual)| usual == dir) {
            Some((label, _)) => of_text(label).to_string(),
            None => crate::style::one_line(&places::label(dir)).into_owned(),
        }
    }

    /// The usual folder `label` names ("Documents"), if it is there.
    fn get(&self, label: &str) -> Option<&Path> {
        self.0.iter().find(|(l, _)| l == label).map(|(_, dir)| dir.as_path())
    }
}

/// A folder's or a file's name as [`Usual::name`] says it, the usual
/// folders read for it. Looks at the disk: call it from a worker.
pub fn name(dir: &Path) -> String {
    Usual::read().name(dir)
}

/// A new document's name: “Untitled”, then “Untitled 2”, “Untitled 3”,
/// in the person's language. Read when its window opens: a window keeps
/// its name if the language changes later ([`UntitledWords`]).
pub fn untitled(number: usize) -> String {
    UntitledWords::now().1.name(number)
}

/// The words a new document's name is made of, “Untitled” and
/// “Untitled {}”, in one language. A window keeps them from when it
/// opened, so its name, its file's name and the numbers checked against
/// its folder stay in that language after the language changes. Words
/// read back that don't each make one file name (a `/`, a NUL, `.` or
/// `..`, a numbered name without its one `{}`) are read as the words of
/// the language chosen now.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(from = "KeptWords")]
pub struct UntitledWords {
    one: String,
    numbered: String,
}

/// [`UntitledWords`] as kept, before they are checked.
#[derive(serde::Deserialize)]
struct KeptWords {
    one: String,
    numbered: String,
}

impl From<KeptWords> for UntitledWords {
    fn from(kept: KeptWords) -> UntitledWords {
        let one_name = |name: &str| !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0']);
        let makes_names = one_name(&kept.one) && kept.numbered.matches("{}").count() == 1 && one_name(&kept.numbered.replacen("{}", "2", 1));
        match makes_names {
            true => UntitledWords { one: kept.one, numbered: kept.numbered },
            false => UntitledWords::now().1,
        }
    }
}

impl UntitledWords {
    /// In the language chosen now, with that language's tag (“de”).
    pub fn now() -> (&'static str, UntitledWords) {
        let (language, [one, numbered]) = crate::words::tr_together(["Untitled", "Untitled {}"]);
        (language.code, UntitledWords { one: one.to_owned(), numbered: numbered.to_owned() })
    }

    /// The name for `number`: “Untitled” for 1, “Untitled 3” for 3.
    pub fn name(&self, number: usize) -> String {
        if number <= 1 { self.one.clone() } else { self.numbered.replacen("{}", &number.to_string(), 1) }
    }

    /// The number a file's stem says in these words: 1 for “Untitled”, 3
    /// for “Untitled 3”, none for “Untitled 03” or anything else.
    fn number(&self, stem: &str) -> Option<usize> {
        if stem == self.one {
            return Some(1);
        }
        let (before, after) = self.numbered.split_once("{}").unwrap_or(("Untitled ", ""));
        let digits = stem.strip_prefix(before)?.strip_suffix(after)?;
        digits.parse::<usize>().ok().filter(|n| *n >= 2 && n.to_string() == digits)
    }

    /// The numbers whose name in these words is taken in `dir`: a file
    /// or folder named “Untitled 3” with any ending or none (“Untitled
    /// 3.rtf”, “Untitled 3”), so a new “Untitled 3.md” never stands
    /// beside another “Untitled 3”. Reads the folder: call it from a
    /// worker.
    pub fn taken(&self, dir: &Path) -> io::Result<BTreeSet<usize>> {
        let mut numbers = BTreeSet::new();
        for entry in std::fs::read_dir(dir)? {
            let name = entry?.file_name();
            // Split off the last ending before reading the stem as text.
            // An ending that isn't UTF-8 still takes the number.
            if let Some(n) = Path::new(&name).file_stem().and_then(|s| s.to_str()).and_then(|s| self.number(s)) {
                numbers.insert(n);
            }
        }
        Ok(numbers)
    }
}

/// The numbers whose untitled name is taken in `dir`
/// ([`UntitledWords::taken`]) in the language chosen now, with that
/// language's tag (“de”): all in that one language however long the
/// folder takes to read, so numbers kept for later count only while it is
/// still the language chosen. Reads the folder: call it from a worker.
pub fn untitled_taken(dir: &Path) -> (&'static str, io::Result<BTreeSet<usize>>) {
    let (language, words) = UntitledWords::now();
    (language, words.taken(dir))
}

/// The lowest number free for a new document: no open document of the
/// app has it (`open`) and nothing in its folder does (`taken`,
/// [`untitled_taken`]), nor a name promised to another row of the same
/// question. Tracker numbers “New Folder” the same way.
pub fn free_number(open: &BTreeSet<usize>, taken: &BTreeSet<usize>) -> usize {
    (1..).find(|n| !open.contains(n) && !taken.contains(n)).unwrap_or(1)
}

/// The new file beside `file` that holds it in another format: its name
/// with its ending changed to `ending` (“Trip plan.txt” beside, “Trip
/// plan.rtf”), or with `ending` added where it has none (“README.rtf”).
/// Whether that is free is [`free_name`]'s to say.
pub fn beside(file: &Path, ending: &str) -> PathBuf {
    let name = file.file_name().map(|n| n.as_bytes()).unwrap_or_default();
    let stem = match name.iter().rposition(|&b| b == b'.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    };
    let mut new = stem.to_vec();
    new.extend_from_slice(b".");
    new.extend_from_slice(ending.trim_start_matches('.').as_bytes());
    file.with_file_name(OsString::from_vec(new))
}

/// `path` if it is free, or the first of “NAME 2.rtf”, “NAME 3.rtf” that
/// is: nothing on the disk at it (a link that leads nowhere counts) and
/// none of `promised`, the names the question has given its other rows
/// already, saved or waiting. Tracker's rule
/// (`olo_files::trash::unique`). A name to try: what puts a file there
/// must refuse a name that is taken meanwhile. Looks at the disk.
pub fn free_name(path: &Path, promised: &[PathBuf]) -> io::Result<PathBuf> {
    free_name_from(std::iter::once(path.to_owned()).chain(olo_files::file::numbered(path)), |p| promised.iter().any(|q| q == p))
}

/// Check an app's own sequence of copy names, in order. A missing
/// folder gives the same error as a free name, so check the folder too.
pub fn free_name_from(names: impl Iterator<Item = PathBuf>, promised: impl Fn(&Path) -> bool) -> io::Result<PathBuf> {
    for name in names.take(crate::files::entry::NAMES_TRIED) {
        if promised(&name) {
            continue;
        }
        match std::fs::symlink_metadata(&name) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let parent = name.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
                if !std::fs::metadata(parent)?.is_dir() {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                return Ok(name);
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// What a Save All row says in place of a name it couldn't check.
pub fn name_error(folder: &Path, error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => tr("You don’t have permission to read that folder.").to_owned(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => tr("The folder no longer exists.").to_owned(),
        io::ErrorKind::AlreadyExists => crate::tr!("New files can’t be saved in “{}” without the risk of replacing another file.", crate::style::one_line(&places::label(folder))),
        _ => crate::tr!("It couldn’t be written ({}).", error),
    }
}

/// How many names a note about new files gives before “and 6 more”.
const NAMES_SAID: usize = 3;

/// The note that says where Save All put the new files it made
/// (`new_files`, one or more, by the paths they were written under):
/// “Saved in Documents” over their names, or “Saved in 2 folders” where
/// they are in more than one. The app adds what shows them (“Show in
/// Tracker”, [`Note::runs`]), since only it can vouch for what it wrote.
/// Naming one folder reads the usual folders from the disk ([`name`]):
/// call it from a worker.
pub fn note(new_files: &[PathBuf]) -> Note {
    // (A file is said once, where it first comes, however many times the
    // run wrote it: the same name in another folder is another file.)
    let mut files: Vec<&PathBuf> = Vec::new();
    for file in new_files {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    let mut folders: Vec<&Path> = Vec::new();
    for dir in files.iter().filter_map(|f| f.parent()) {
        if !folders.contains(&dir) {
            folders.push(dir);
        }
    }
    let summary = match folders.as_slice() {
        [one] => crate::tr!("Saved in {}", name(one)),
        _ => count(folders.len() as u64, "Saved in 1 folder", "Saved in {n} folders"),
    };
    // A name's own spaces don't break: a line never ends inside one.
    let said = |path: &&PathBuf| places::label(path).replace(' ', "\u{a0}");
    let mut names: Vec<String> = files.iter().take(NAMES_SAID).map(said).collect();
    if files.len() > NAMES_SAID {
        names.push(count((files.len() - NAMES_SAID) as u64, "and 1 more", "and {n} more"));
    }
    // The notifier escapes the body. The service reads the summary as markup too.
    Note::new(notify::escape(&summary)).body(names.join(", "))
}

/// The usual folders a document app's menu offers
/// ([`FolderMenu::new`]): StyledEdit's.
pub const DOCUMENT_FOLDERS: &[&str] = &["Documents", "Desktop", "Home"];

/// The usual folders a picture app's menu offers: Screenshot's.
pub const PICTURE_FOLDERS: &[&str] = &["Home", "Desktop", "Pictures"];

/// What a “save in” menu offers: the folder in use first when it is none
/// of the usual ones, then the app's usual folders, then Choose a
/// Folder…, which asks with a folder panel. Screenshot's “Save in:”
/// menu, for every app that has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderMenu {
    folders: Vec<PathBuf>,
    /// Each folder's words.
    labels: Vec<SharedString>,
    selected: usize,
}

/// What a choice in a [`FolderMenu`] asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picked {
    Folder(PathBuf),
    /// Choose a Folder…: ask with a folder panel titled “Choose a
    /// Folder”.
    Choose,
}

impl FolderMenu {
    /// The menu for an app whose folder is `chosen` (None: `own`, its own
    /// folder), offering `offered` of the usual folders as read
    /// ([`Usual::read`]), in that order ([`DOCUMENT_FOLDERS`],
    /// [`PICTURE_FOLDERS`]).
    pub fn new(chosen: Option<&Path>, own: &Path, usual: &Usual, offered: &[&str]) -> FolderMenu {
        // (In the order offered, each folder once, by the label it is
        // offered under: Pictures kept in Documents is “Pictures” here.)
        let (mut folders, mut labels): (Vec<PathBuf>, Vec<SharedString>) = (Vec::new(), Vec::new());
        for (label, folder) in offered.iter().filter_map(|label| Some((label, usual.get(label)?))) {
            if !folders.iter().any(|f| f == folder) {
                folders.push(folder.to_owned());
                labels.push(of_text(label).to_string().into());
            }
        }
        let current = chosen.unwrap_or(own);
        if !folders.iter().any(|f| f == current) {
            folders.insert(0, current.to_owned());
            labels.insert(0, usual.name(current).into());
        }
        let selected = folders.iter().position(|f| f == current).unwrap_or(0);
        FolderMenu { folders, labels, selected }
    }

    /// The menu of a document app ([`DOCUMENT_FOLDERS`]) while the usual
    /// folders are being read: the folder in use by its own name
    /// (`chosen`), or “Documents” where the app's own is used, among the
    /// usual three by their words, so it is as wide as it will be once
    /// they are read. Its field is shown turned off
    /// ([`FolderMenu::waiting`]).
    pub fn reading(chosen: Option<&Path>) -> FolderMenu {
        let current = chosen.map_or_else(|| tr("Documents").to_owned(), places::label);
        let labels = [current.as_str(), tr("Documents"), tr("Desktop"), tr("Home")].into_iter().map(|l| SharedString::from(l.to_owned())).collect();
        FolderMenu { folders: Vec::new(), labels, selected: 0 }
    }

    /// Whether it is [`FolderMenu::reading`]'s: nothing in it can be
    /// chosen yet.
    pub fn waiting(&self) -> bool {
        self.folders.is_empty()
    }

    /// Its items' words, the last being Choose a Folder….
    pub fn labels(&self) -> Vec<SharedString> {
        self.labels.iter().cloned().chain([SharedString::from(tr("Choose a Folder…"))]).collect()
    }

    /// The item that is the folder in use.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// What the item at `index` asks for.
    pub fn picked(&self, index: usize) -> Picked {
        self.folders.get(index).map_or(Picked::Choose, |f| Picked::Folder(f.clone()))
    }

    /// The menu as a field named `id`, the folder in use chosen, as wide
    /// as its longest item: turned off while the usual folders are read.
    /// Give it its label and what a choice does ([`FolderMenu::picked`]).
    pub fn field(&self, id: impl Into<SharedString>) -> MenuField {
        MenuField::new(id, self.labels(), self.selected).enabled(!self.waiting())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new document takes the lowest number no open window has and
    /// nothing in its folder has under any ending or none: never a
    /// “Untitled 3.md” beside a “Untitled 3.rtf”. A name beside a file,
    /// taken on the disk or promised to another row, takes Tracker's
    /// next number, so two rows never write one file.
    #[test]
    fn new_names_are_free_of_open_windows_files_and_promised_rows() {
        crate::test_language::in_language("en", || {
            let dir = crate::test_dir::new("save-folder-");
            let d = dir.path();
            for taken in ["Untitled.txt", "Untitled 3.rtf", "Untitled 4", "Untitled 05.md", "Untitled 6.tar.gz", "Report.rtf", "Report 2.rtf"] {
                std::fs::write(d.join(taken), "").unwrap();
            }
            // An ending that isn't UTF-8 still takes its number.
            std::fs::write(d.join(std::ffi::OsStr::from_bytes(b"Untitled 7.\xff")), "").unwrap();
            std::os::unix::fs::symlink(d.join("gone"), d.join("Report 4.rtf")).unwrap();
            let (language, taken) = untitled_taken(d);
            let taken = taken.unwrap();
            assert_eq!((language, &taken), ("en", &BTreeSet::from([1, 3, 4, 7])));
            assert_eq!(free_number(&BTreeSet::from([2]), &taken), 5, "2 is open, 1, 3 and 4 are on the disk");
            assert_eq!(free_number(&BTreeSet::new(), &BTreeSet::new()), 1);
            assert_eq!(untitled(1), "Untitled");
            assert_eq!(untitled(5), "Untitled 5");

            let report = beside(&d.join("Report.docx"), "rtf");
            assert_eq!(report, d.join("Report.rtf"));
            assert_eq!(beside(&d.join("README"), ".rtf"), d.join("README.rtf"));
            let first = free_name(&report, &[]).unwrap();
            assert_eq!(first, d.join("Report 3.rtf"));
            assert_eq!(free_name(&beside(&d.join("Report.odt"), "rtf"), &[first]).unwrap(), d.join("Report 5.rtf"), "3 promised, 4 a link that leads nowhere");
            assert_eq!(free_name(&d.join("Trip plan.rtf"), &[]).unwrap(), d.join("Trip plan.rtf"));
            assert!(untitled_taken(&report).1.is_err());
            assert!(free_name(&report.join("Notes.md"), &[]).is_err());
            assert!(free_name(&d.join("gone/Notes.md"), &[]).is_err());
        });
    }

    /// A folder the settings can't hold as it is (its path isn't UTF-8) is
    /// refused and the choice before it kept: held with its bytes
    /// replaced, the setting would send new documents to another folder.
    #[test]
    fn a_folder_the_settings_cant_hold_is_refused_and_the_choice_kept() {
        let mut settings = Settings::default();
        assert!(choose(&mut settings, "olo-styled-edit", Some(Path::new("/work/notes"))));
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"/work/caf\xe9"));
        assert!(!choose(&mut settings, "olo-styled-edit", Some(odd)));
        assert_eq!(chosen(&settings, "olo-styled-edit"), Some(PathBuf::from("/work/notes")));
    }

    /// Documents is the folder `user-dirs.dirs` names, or Home: never an
    /// old `~/Documents` the file turned off, and never Home where
    /// Desktop and Documents are one folder. (Each case in a process of
    /// its own, with its own `HOME` and `XDG_CONFIG_HOME`.)
    #[test]
    #[cfg(feature = "lint")]
    fn documents_is_the_folder_user_dirs_names_or_home() {
        if let Some(want) = std::env::var_os("SAVE_FOLDER_DOCUMENTS") {
            assert_eq!(documents(), PathBuf::from(want));
            return;
        }
        let dir = crate::test_dir::new("documents-");
        let off = dir.path().join("off");
        std::fs::create_dir_all(off.join("Documents")).unwrap();
        in_own_home(&off, None, &off.join("Documents"));
        in_own_home(&off, Some("XDG_DOCUMENTS_DIR=\"$HOME/\"\n"), &off);
        let (home, shared) = (dir.path().join("home"), dir.path().join("work"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        let dirs = format!("XDG_DESKTOP_DIR=\"{0}\"\nXDG_DOCUMENTS_DIR=\"{0}\"\n", shared.display());
        in_own_home(&home, Some(&dirs), &shared);
    }

    /// Runs this thread's test again in a process of its own, with `home`
    /// as its home and `dirs` as its `user-dirs.dirs`. There the test
    /// checks that Documents is `want`.
    #[cfg(feature = "lint")]
    fn in_own_home(home: &Path, dirs: Option<&str>, want: &Path) {
        std::fs::create_dir_all(home.join(".config")).unwrap();
        if let Some(dirs) = dirs {
            std::fs::write(home.join(".config/user-dirs.dirs"), dirs).unwrap();
        }
        let test = std::thread::current().name().unwrap().to_owned();
        crate::lint::own_program_with(&test, |command| {
            command.env("HOME", home).env("XDG_CONFIG_HOME", home.join(".config")).env("SAVE_FOLDER_DOCUMENTS", want).env("OLO_LANGUAGE", "en");
        });
    }

    /// Pictures kept in the Documents folder (`user-dirs.dirs` names one
    /// folder for both) is still offered as Pictures, where Screenshot
    /// saves: the menu had only Home and Desktop.
    #[test]
    fn a_folder_two_labels_name_is_offered_under_the_one_asked_for() {
        crate::test_language::in_language("en", || {
            let dir = crate::test_dir::new("usual-");
            let (home, config) = (dir.path().join("home"), dir.path().join("home/.config"));
            let shared = home.join("Files");
            for folder in [&shared, &home.join("Desktop"), &config] {
                std::fs::create_dir_all(folder).unwrap();
            }
            std::fs::write(config.join("user-dirs.dirs"), "XDG_DOCUMENTS_DIR=\"$HOME/Files\"\nXDG_PICTURES_DIR=\"$HOME/Files\"\n").unwrap();
            let usual = Usual(places::labelled_in(&home, &config));
            let menu = FolderMenu::new(None, &shared, &usual, &["Home", "Desktop", "Pictures"]);
            assert_eq!(menu.labels(), ["Home", "Desktop", "Pictures", "Choose a Folder…"].map(SharedString::from));
            assert_eq!(menu.folders, [home.clone(), home.join("Desktop"), shared.clone()]);
            assert_eq!(menu.selected, 2, "the folder it saves in is chosen");
        });
    }

    /// Where Save All put its new files: the folder named when they are
    /// all in one, counted when they are in several, and at most three
    /// names, each one never broken across a line. A file a run wrote
    /// twice is one file, named and counted once, where it first came,
    /// as Show in Tracker shows it; a file of the same name in another
    /// folder is another. Before, the note named it twice.
    #[test]
    fn the_note_names_one_folder_or_counts_several() {
        let one = note(&["/work/Untitled.md".into(), "/work/Untitled 2.md".into(), "/work/Untitled.md".into()]);
        assert_eq!(one.summary, "Saved in work");
        let marked = note(&["/Work & <b>notes/a&b.md".into()]);
        assert_eq!(marked.summary, "Saved in Work &amp; &lt;b&gt;notes");
        assert_eq!(marked.body, "a&b.md");
        assert_eq!(one.body, "Untitled.md, Untitled\u{a0}2.md");
        let files: Vec<PathBuf> = ["/work/a.md", "/notes/b.rtf", "/work/a.md", "/work/c.md", "/work/d.md", "/notes/e.rtf"].map(PathBuf::from).to_vec();
        let several = note(&files);
        assert_eq!(several.summary, "Saved in 2 folders");
        assert_eq!(several.body, "a.md, b.rtf, c.md, and 2 more");
        let apart = note(&["/work/Notes.md".into(), "/notes/Notes.md".into()]);
        assert_eq!(apart.summary, "Saved in 2 folders");
        assert_eq!(apart.body, "Notes.md, Notes.md");
    }
}

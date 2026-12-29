//! The app gets a name for display and a token for each entry. Only the
//! current listing and its ancestors stay open. A refresh retires the rows.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{File, Metadata},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    file_panel::{FilePanel, PanelResult},
    files::{
        Identity,
        entry::{Entry, Held, System},
    },
};
use rustix::fs::{CWD, Dir, Mode, OFlags, ResolveFlags, openat2};
use serde::Serialize;

use super::Choices;

const ROWS: usize = 128;
const DEPTH: usize = 32;
const ENTRIES: usize = 25_000;
const PREVIEW: u64 = 16 * 1024;
const COPY: u64 = 64 * 1024 * 1024;
const STALE: &str = "This item has changed or moved. Refresh the folder or choose it again.";
const UNAVAILABLE: &str = "Choose a folder you can read directly, without a symbolic link.";
const SAVE_ERROR: &str = "Couldn’t save the copy. Check the destination and choose a new name.";

type Checked<T> = Result<T, &'static str>;

#[derive(Default)]
pub(super) struct Folders {
    current: Option<Arc<Listing>>,
}

struct Listing {
    usage: bool,
    here: Arc<Place>,
    rows: HashMap<String, Arc<Place>>,
}

struct Place {
    // Only the root has an absolute path, supplied by the folder panel.
    path: PathBuf,
    parent: Option<Arc<Place>>,
    depth: usize,
    token: String,
    held: File,
    folder: bool,
    id: Identity,
    changed: (i64, i64),
}

fn root(path: &Path) -> Checked<File> {
    if !path.is_absolute() {
        return Err(UNAVAILABLE);
    }
    openat2(CWD, path, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::NO_SYMLINKS).map(File::from).map_err(|_| UNAVAILABLE)
}

fn child(parent: &File, name: &Path, flags: OFlags) -> Checked<File> {
    let within = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV;
    openat2(parent, name, flags | OFlags::CLOEXEC, Mode::empty(), within).map(File::from).map_err(|_| STALE)
}

fn inspect(parent: &File, name: &Path, inode: u64) -> Checked<(File, Metadata)> {
    let held = child(parent, name, OFlags::PATH)?;
    let meta = held.metadata().map_err(|_| STALE)?;
    if inode != meta.ino() || !(meta.is_dir() || meta.is_file()) {
        return Err(STALE);
    }
    Ok((held, meta))
}

fn same_node(a: Identity, b: Identity) -> bool {
    a.dev == b.dev && a.ino == b.ino
}

fn held_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

impl Place {
    fn chosen(path: PathBuf) -> Checked<Arc<Self>> {
        let held = root(&path)?;
        let meta = held.metadata().map_err(|_| UNAVAILABLE)?;
        Self::new(path, None, held, &meta)
    }

    fn new(path: PathBuf, parent: Option<Arc<Place>>, held: File, meta: &Metadata) -> Checked<Arc<Self>> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| "Couldn’t open this folder. Try again.")?;
        Ok(Arc::new(Self {
            path,
            depth: parent.as_ref().map_or(0, |p| p.depth + 1),
            parent,
            token: format!("{:032x}", u128::from_be_bytes(random)),
            held,
            folder: meta.is_dir(),
            id: Identity::of(meta),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }))
    }

    fn name(&self) -> String {
        self.path.file_name().map_or_else(|| "File System".to_owned(), olo_kit::files::display_basename)
    }

    // Keeping each handle open rules out inode reuse. A directory may gain
    // children, but a file must still be the version shown in the listing.
    fn check(&self) -> Checked<()> {
        let now = if let Some(parent) = &self.parent {
            parent.check()?;
            child(&parent.held, &self.path, OFlags::PATH)?
        } else {
            root(&self.path).map_err(|_| STALE)?
        };
        let meta = now.metadata().map_err(|_| STALE)?;
        let id = Identity::of(&meta);
        if !same_node(id, self.id) || (!self.folder && (id != self.id || self.changed != (meta.ctime(), meta.ctime_nsec()))) {
            return Err(STALE);
        }
        if !self.folder && meta.nlink() != 1 {
            return Err("This file has more than one hard link. Choose a file with a single name.");
        }
        Ok(())
    }

    fn reader(&self) -> Checked<File> {
        self.check()?;
        // Reopen the checked regular file itself. A pipe or device put at
        // the old name can never be opened by this read.
        File::open(held_path(&self.held)).map_err(|_| "Couldn’t read this file. Check its permissions.")
    }
}

#[derive(Default, Serialize)]
struct Totals {
    bytes: u64,
    files: usize,
    folders: usize,
    partial: bool,
}

impl Totals {
    fn add(&mut self, child: &Self) {
        self.bytes = self.bytes.saturating_add(child.bytes).min(i64::MAX as u64);
        self.files += child.files;
        self.folders += child.folders;
        self.partial |= child.partial;
    }
}

#[derive(Serialize)]
struct Item {
    name: String,
    token: String,
    folder: bool,
    modified: i64,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Default, Serialize)]
struct Page {
    cursor: String,
    parent: String,
    name: String,
    error: &'static str,
    items: Vec<Item>,
    #[serde(flatten)]
    totals: Totals,
}

struct Found {
    path: PathBuf,
    held: File,
    meta: Metadata,
    totals: Totals,
}

struct Scan<'a> {
    stop: &'a AtomicBool,
    until: Instant,
    left: usize,
    usage: bool,
    linked: HashSet<(u64, u64)>,
}

impl<'a> Scan<'a> {
    fn new(stop: &'a AtomicBool, usage: bool) -> Self {
        Self { stop, usage, until: Instant::now() + Duration::from_secs(2), left: ENTRIES, linked: HashSet::new() }
    }

    fn walk(&mut self, dir: &File, depth: usize, mut rows: Option<&mut Vec<Found>>) -> Checked<Totals> {
        let mut total = Totals::default();
        if self.usage {
            total.bytes = dir.metadata().map_err(|_| UNAVAILABLE)?.blocks().saturating_mul(512);
        }
        let opened = child(dir, Path::new("."), OFlags::DIRECTORY | OFlags::RDONLY).map_err(|_| UNAVAILABLE)?;
        let entries = Dir::new(opened).map_err(|_| UNAVAILABLE)?;
        for item in entries {
            let Ok(item) = item else {
                total.partial = true;
                break;
            };
            let name = item.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            if self.left == 0 || self.stop.load(Ordering::Relaxed) || Instant::now() >= self.until {
                total.partial = true;
                break;
            }
            self.left -= 1;
            let path = Path::new(OsStr::from_bytes(name));
            let Ok((held, meta)) = inspect(dir, path, item.ino()) else {
                total.partial = true;
                continue;
            };
            let mut totals = Totals::default();
            if meta.is_dir() {
                total.folders += 1;
                if self.usage {
                    if depth >= DEPTH {
                        totals.partial = true;
                    } else {
                        totals = self.walk(&held, depth + 1, None).unwrap_or_else(|_| Totals { partial: true, ..Totals::default() });
                    }
                }
            } else {
                totals.files = 1;
                if !self.usage {
                    totals.bytes = meta.len();
                } else if meta.nlink() == 1 || self.linked.insert((meta.dev(), meta.ino())) {
                    totals.bytes = meta.blocks().saturating_mul(512);
                }
            }
            total.add(&totals);
            if let Some(visible) = rows.as_deref_mut() {
                // Keep only the largest rows in DiskUsage, even if the
                // directory lists a large file last.
                let pos = visible.partition_point(|other| {
                    let order = if self.usage { totals.bytes.cmp(&other.totals.bytes) } else { meta.is_dir().cmp(&other.meta.is_dir()) };
                    order.then_with(|| other.path.as_path().cmp(path)).is_lt()
                });
                if visible.len() == ROWS {
                    total.partial = true;
                    if pos == ROWS {
                        continue;
                    }
                    visible.pop();
                }
                visible.insert(pos, Found { path: path.into(), held, meta, totals });
            }
        }
        Ok(total)
    }
}

fn current(choices: &Choices, usage: bool) -> Checked<Arc<Listing>> {
    choices.folders.lock().map_err(|_| STALE)?.current.clone().filter(|listing| listing.usage == usage).ok_or(STALE)
}

fn list(choices: &Choices, here: Arc<Place>, usage: bool) -> Checked<Page> {
    if here.depth > DEPTH {
        return Err("To go deeper, choose this folder in the folder panel.");
    }
    here.check()?;
    let mut found = Vec::new();
    let totals = Scan::new(&choices.cancel.stop, usage).walk(&here.held, 0, Some(&mut found))?;
    if choices.cancel.stop.load(Ordering::Relaxed) {
        return Err("The folder scan was cancelled.");
    }
    let mut page = Page { cursor: here.token.clone(), parent: here.parent.as_ref().map(|p| p.token.clone()).unwrap_or_default(), name: here.name(), totals, ..Page::default() };
    let mut rows = HashMap::new();
    for Found { path, held, meta, totals } in found {
        let place = Place::new(path, Some(here.clone()), held, &meta)?;
        let modified = meta.mtime().saturating_mul(1000).saturating_add(meta.mtime_nsec() / 1_000_000);
        page.items.push(Item { name: place.name(), token: place.token.clone(), folder: place.folder, modified, totals });
        rows.insert(place.token.clone(), place);
    }
    here.check()?;
    if choices.cancel.stop.load(Ordering::Relaxed) {
        return Err("The folder scan was cancelled.");
    }
    let listing = Arc::new(Listing { usage, here, rows });
    let old = choices.folders.lock().map_err(|_| STALE)?.current.replace(listing);
    choices.used_desktop.store(true, Ordering::Release);
    drop(old);
    Ok(page)
}

fn navigate(choices: &Choices, cursor: &str, usage: bool) -> Checked<Option<Page>> {
    let here = if cursor.is_empty() {
        let (title, purpose) = if usage {
            ("Measure a Folder", "can read names and disk usage in this folder and its subfolders.")
        } else {
            ("Browse a Folder", "can list this folder and its subfolders, read text previews and ask where to save copies.")
        };
        let panel = FilePanel::folder(PathBuf::new()).message(format!("The otalk app “{}” {purpose}", choices.app));
        let answer = choices.choose(title, panel).map_err(|_| "The folder panel closed.")?;
        let PanelResult::Chosen(path) = answer.result else { return Ok(None) };
        Place::chosen(path)?
    } else {
        let listing = current(choices, usage)?;
        if listing.here.token == cursor {
            listing.here.clone()
        } else if let Some(parent) = listing.here.parent.as_ref().filter(|p| p.token == cursor) {
            parent.clone()
        } else {
            listing.rows.get(cursor).filter(|p| p.folder).cloned().ok_or(STALE)?
        }
    };
    list(choices, here, usage).map(Some)
}

pub(super) fn browse(choices: &mut Choices, cursor: &str, usage: bool) -> Result<String, String> {
    let result = if choices.private {
        Err("Folder panels are unavailable in private windows.")
    } else if choices.cancel.stop.load(Ordering::Relaxed) {
        Ok(None)
    } else {
        navigate(choices, cursor, usage)
    };
    let page = match result {
        _ if choices.cancel.stop.load(Ordering::Relaxed) => return Ok(String::new()),
        Ok(None) => return Ok(String::new()),
        Ok(Some(page)) => page,
        Err(error) => Page { error, ..Page::default() },
    };
    serde_json::to_string(&page).map_err(|e| e.to_string())
}

#[derive(Default, Serialize)]
struct Outcome {
    text: String,
    partial: bool,
    copied: bool,
    error: &'static str,
}

fn preview(place: &Place) -> Checked<Outcome> {
    let size = place.id.size.min(PREVIEW);
    let mut bytes = vec![0; size as usize];
    place.reader()?.read_exact(&mut bytes).map_err(|_| STALE)?;
    place.check()?;
    let partial = size < place.id.size;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(e) if partial && e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or_default(),
        Err(_) => return Err("Preview needs a UTF-8 text file."),
    };
    if text.contains('\0') {
        return Err("This file contains binary data. Choose a text file to preview.");
    }
    Ok(Outcome { text: text.to_owned(), partial, ..Outcome::default() })
}

fn copy(choices: &Choices, place: &Place, path: &Path, replacing: Option<Identity>) -> Checked<()> {
    if place.id.size > COPY || choices.cancel.stop.load(Ordering::Relaxed) {
        return Err(SAVE_ERROR);
    }
    if replacing.is_some_and(|id| same_node(id, place.id)) {
        return Err("Choose a different name or folder for the copy.");
    }
    let mut source = place.reader()?;
    let folder = path.parent().ok_or(SAVE_ERROR)?;
    let parent = root(folder).map_err(|_| SAVE_ERROR)?;
    let entry = Entry::leaf(&held_path(&parent), path.file_name().ok_or(SAVE_ERROR)?).map_err(|_| SAVE_ERROR)?;
    entry.in_its_folder().map_err(|_| SAVE_ERROR)?;
    if entry.look().map_err(|_| SAVE_ERROR)? != replacing.map_or(Held::Nothing, Held::File) {
        return Err(SAVE_ERROR);
    }
    let until = Instant::now() + Duration::from_secs(5);
    let mut draft = entry.draft(0o600).map_err(|_| SAVE_ERROR)?;
    let mut bytes = vec![0; 64 * 1024];
    let mut left = place.id.size;
    while left > 0 {
        if choices.cancel.stop.load(Ordering::Relaxed) || Instant::now() >= until {
            return Err("The copy stopped before it could finish.");
        }
        let n = left.min(bytes.len() as u64) as usize;
        source.read_exact(&mut bytes[..n]).map_err(|_| STALE)?;
        draft.write(&bytes[..n]).map_err(|_| SAVE_ERROR)?;
        left -= n as u64;
    }
    draft.seal(None).map_err(|_| SAVE_ERROR)?;
    place.check()?;
    if !current(choices, false)?.rows.contains_key(&place.token) {
        return Err(STALE);
    }
    let named = root(folder).map_err(|_| SAVE_ERROR)?.metadata().map_err(|_| SAVE_ERROR)?;
    let held = parent.metadata().map_err(|_| SAVE_ERROR)?;
    if !same_node(Identity::of(&named), Identity::of(&held)) || choices.cancel.stop.load(Ordering::Relaxed) || Instant::now() >= until {
        return Err(SAVE_ERROR);
    }
    match replacing {
        Some(old) => entry.replace(draft, &old, &System),
        None => entry.put_new(draft, &System),
    }
    .map_err(|_| SAVE_ERROR)?;
    Ok(())
}

fn act(choices: &Choices, item: &str, command: &str) -> Checked<Option<Outcome>> {
    let listing = current(choices, false)?;
    let file = listing.rows.get(item).filter(|p| !p.folder).ok_or(STALE)?;
    match command {
        "preview" => preview(file).map(Some),
        "copy" => {
            file.check()?;
            if file.id.size > COPY {
                return Err("Choose a file no larger than 64 MiB to copy.");
            }
            let answer = choices
                .choose("Save As", FilePanel::save(PathBuf::new(), file.path.file_name().ok_or(STALE)?).message(format!("The otalk app “{}” will copy “{}” here.", choices.app, file.name())))
                .map_err(|_| SAVE_ERROR)?;
            let PanelResult::Chosen(path) = answer.result else { return Ok(None) };
            if !Arc::ptr_eq(&current(choices, false)?, &listing) || choices.cancel.stop.load(Ordering::Relaxed) {
                return Err(STALE);
            }
            copy(choices, file, &path, answer.replacing)?;
            Ok(Some(Outcome { copied: true, ..Outcome::default() }))
        }
        _ => Err("Choose Preview or Save As."),
    }
}

pub(super) fn file_action(choices: &mut Choices, item: &str, command: &str) -> Result<String, String> {
    let result = if choices.private {
        Err("File actions are unavailable in private windows.")
    } else if choices.cancel.stop.load(Ordering::Relaxed) {
        Ok(None)
    } else {
        act(choices, item, command)
    };
    let outcome = match result {
        _ if choices.cancel.stop.load(Ordering::Relaxed) => return Ok(String::new()),
        Ok(None) => return Ok(String::new()),
        Ok(Some(outcome)) => outcome,
        Err(error) => Outcome { error, ..Outcome::default() },
    };
    serde_json::to_string(&outcome).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use serde_json::Value;

    use super::*;
    use crate::files::Cancellation;

    fn selected(path: &Path, usage: bool) -> (Choices, Page) {
        let choices = Choices::new(Cancellation::default());
        let page = list(&choices, Place::chosen(path.into()).unwrap(), usage).unwrap();
        (choices, page)
    }

    fn token(page: &Page, name: &str) -> String {
        page.items.iter().find(|i| i.name == name).unwrap().token.clone()
    }

    fn json(text: Result<String, String>) -> Value {
        serde_json::from_str(&text.unwrap()).unwrap()
    }

    #[test]
    fn navigation_stays_within_one_window_listing_and_purpose() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("Plans");
        fs::create_dir(&sub).unwrap();
        fs::write(root.path().join("Agenda"), "Tuesday").unwrap();
        fs::write(sub.join("Minutes"), "Wednesday").unwrap();
        let (mut choices, page) = selected(root.path(), false);
        assert!(page.parent.is_empty());
        assert_eq!(page.items[0].name, "Plans");
        assert_eq!((page.totals.bytes, page.totals.files, page.totals.folders), (7, 1, 1));
        assert!(!page.totals.partial);
        let plans = token(&page, "Plans");
        let agenda = token(&page, "Agenda");
        let raw = sub.to_str().unwrap();
        for bad in [raw, "..", &agenda] {
            assert_eq!(json(browse(&mut choices, bad, false))["error"], STALE);
        }
        let mut other = Choices::new(Cancellation::default());
        assert_eq!(json(browse(&mut other, &plans, false))["error"], STALE);
        assert_eq!(json(browse(&mut choices, &plans, true))["error"], STALE);
        assert_eq!(json(file_action(&mut choices, raw, "preview"))["error"], STALE);
        assert_ne!(json(file_action(&mut choices, &agenda, "open"))["error"], "");
        assert_eq!(json(file_action(&mut choices, &agenda, "preview"))["text"], "Tuesday");
        let down = json(browse(&mut choices, &plans, false));
        assert!(!down.to_string().contains(root.path().to_str().unwrap()));
        assert_eq!(down["items"][0]["name"], "Minutes");
        assert_eq!(down["parent"], page.cursor);
        assert_eq!(json(file_action(&mut choices, &agenda, "preview"))["error"], STALE);
        let up = json(browse(&mut choices, &page.cursor, false));
        assert_eq!(up["cursor"], page.cursor);
        assert_ne!(up["items"][0]["token"], plans);
        assert_eq!(json(browse(&mut choices, &plans, false))["error"], STALE);
        let (mut usage, measured) = selected(root.path(), true);
        assert_eq!(json(file_action(&mut usage, &token(&measured, "Agenda"), "preview"))["error"], STALE);
    }

    #[test]
    fn links_and_replaced_files_or_ancestors_cannot_redirect_a_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("chosen");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("draft");
        fs::write(&path, "first").unwrap();
        fs::write(tmp.path().join("other"), "outside").unwrap();
        symlink("../other", dir.join("link")).unwrap();
        symlink(&dir, tmp.path().join("alias")).unwrap();
        assert!(Place::chosen(tmp.path().join("alias")).is_err());
        let (mut choices, page) = selected(&dir, false);
        assert!(page.totals.partial);
        assert_eq!(page.items.len(), 1);
        let old = token(&page, "draft");
        fs::rename(tmp.path().join("other"), &path).unwrap();
        assert_eq!(json(file_action(&mut choices, &old, "preview"))["error"], STALE);
        let (mut choices, page) = selected(&dir, false);
        fs::write(&path, "edited in place").unwrap();
        assert_eq!(json(file_action(&mut choices, &token(&page, "draft"), "preview"))["error"], STALE);
        let (mut choices, page) = selected(&dir, false);
        fs::rename(&dir, tmp.path().join("moved")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(&path, "replacement").unwrap();
        assert_eq!(json(browse(&mut choices, &page.cursor, false))["error"], STALE);
        assert_eq!(json(file_action(&mut choices, &token(&page, "draft"), "preview"))["error"], STALE);
    }

    #[test]
    fn usage_counts_allocated_blocks_once_and_can_drill_into_a_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("Archive");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("data");
        File::create(&file).unwrap().set_len(10 * 1024 * 1024).unwrap();
        fs::write(sub.join("text"), vec![1; 8192]).unwrap();
        fs::hard_link(sub.join("text"), sub.join("second")).unwrap();
        let bytes = |p: &Path| fs::metadata(p).unwrap().blocks() * 512;
        let inside = bytes(&sub) + bytes(&file) + bytes(&sub.join("text"));
        let (mut choices, page) = selected(tmp.path(), true);
        assert!(!page.totals.partial);
        assert_eq!(page.totals.bytes, bytes(tmp.path()) + inside);
        assert_eq!(page.items[0].totals.bytes, inside);
        assert_eq!((page.totals.files, page.totals.folders), (3, 1));
        let child = json(browse(&mut choices, &token(&page, "Archive"), true));
        assert_eq!(child["bytes"], inside);
        assert_eq!(child["files"], 3);
        let (mut tracker, page) = selected(&sub, false);
        let denied = json(file_action(&mut tracker, &token(&page, "second"), "preview"));
        assert_eq!(denied["text"], "");
        assert_ne!(denied["error"], "");
    }

    #[test]
    fn a_limited_scan_marks_partial_and_cancellation_publishes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("Sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("child"), "a").unwrap();
        for n in 0..ROWS {
            fs::write(tmp.path().join(format!("{n:03}")), []).unwrap();
        }
        let (mut choices, page) = selected(tmp.path(), false);
        assert_eq!(page.items.len(), ROWS);
        assert_eq!(page.totals.files, ROWS);
        assert!(page.totals.partial);
        let (_, measured) = selected(tmp.path(), true);
        assert!(measured.totals.partial);
        assert_eq!(measured.totals.files, ROWS + 1);
        assert!(measured.items.windows(2).all(|pair| pair[0].totals.bytes >= pair[1].totals.bytes));
        let dir = root(tmp.path()).unwrap();
        let mut scan = Scan::new(&choices.cancel.stop, true);
        scan.left = 1;
        assert!(scan.walk(&dir, 0, None).unwrap().partial);
        let mut scan = Scan::new(&choices.cancel.stop, true);
        scan.until = Instant::now();
        assert!(scan.walk(&dir, 0, None).unwrap().partial);
        let limited = Scan::new(&choices.cancel.stop, true).walk(&dir, DEPTH, None).unwrap();
        assert!(limited.partial);
        assert_eq!(limited.files, ROWS);
        choices.cancel.cancel();
        assert!(browse(&mut choices, &page.cursor, false).unwrap().is_empty());
        assert!(file_action(&mut choices, &token(&page, "000"), "preview").unwrap().is_empty());
        assert!(list(&choices, Place::chosen(sub).unwrap(), true).is_err());
        assert!(current(&choices, false).is_ok());
    }

    #[test]
    fn preview_stops_at_a_character_boundary_and_rejects_binary_data() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = "a".repeat(PREVIEW as usize - 1);
        fs::write(tmp.path().join("note"), format!("{prefix}海")).unwrap();
        fs::write(tmp.path().join("binary"), b"not\0text").unwrap();
        let (mut choices, page) = selected(tmp.path(), false);
        let preview = json(file_action(&mut choices, &token(&page, "note"), "preview"));
        assert_eq!(preview["text"], prefix);
        assert_eq!(preview["partial"], true);
        let binary = json(file_action(&mut choices, &token(&page, "binary"), "preview"));
        assert_ne!(binary["error"], "");
        assert_eq!(binary["text"], "");
        let mut private = choices.private(true);
        assert_ne!(json(browse(&mut private, "", false))["error"], "");
        assert_ne!(json(file_action(&mut private, &token(&page, "note"), "copy"))["error"], "");
    }

    #[test]
    fn save_as_checks_the_source_and_only_replaces_the_approved_version() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("original");
        fs::write(&path, b"\xff\0copied").unwrap();
        let (choices, page) = selected(tmp.path(), false);
        let listing = current(&choices, false).unwrap();
        let source = &listing.rows[&token(&page, "original")];
        let dest = tmp.path().join("copy");
        copy(&choices, source, &dest, None).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"\xff\0copied");
        assert!(copy(&choices, source, &path, Some(source.id)).is_err());
        let approved = Identity::at(&dest).unwrap();
        fs::write(&dest, "changed").unwrap();
        assert!(copy(&choices, source, &dest, approved).is_err());
        assert!(copy(&choices, source, &dest, None).is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "changed");
        copy(&choices, source, &dest, Identity::at(&dest).unwrap()).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&dest, &alias).unwrap();
        assert!(copy(&choices, source, &alias, Identity::at(&dest).unwrap()).is_err());
        let another = tmp.path().join("another");
        let refreshed = list(&choices, listing.here.clone(), false).unwrap();
        assert_ne!(token(&refreshed, "original"), source.token);
        assert!(copy(&choices, source, &another, None).is_err());
        assert!(!another.exists());
        let listing = current(&choices, false).unwrap();
        let source = &listing.rows[&token(&refreshed, "original")];
        fs::write(&path, "revised").unwrap();
        assert!(copy(&choices, source, &dest, Identity::at(&dest).unwrap()).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"\xff\0copied");
        choices.cancel.cancel();
        assert!(copy(&choices, source, &another, None).is_err());
        assert!(!another.exists());
    }
}

//! To-Do's lists on disk. A folder of lists (`$XDG_DATA_HOME/olo/todo`;
//! `OLO_TODO_DIR` for tests), each list a folder of to-dos, each to-do a
//! file of its own (`UID.ics`, one `VTODO`): the layout vdirsyncer and
//! todoman call a vdir, so other programs read, change and sync them as
//! they are. As BeOS kept a person's things (People, Mail): each a file,
//! found and followed as it changes, wherever it's changed from.
//!
//! A list's name and colour are files beside its to-dos (`displayname`,
//! `color`: `#RRGGBB`), as a vdir keeps them; its sections, in their
//! order, are To-Do's own (`olo-sections`, one a line). Files attached to
//! a to-do are kept with its list, out of the way of programs that read
//! only `.ics` files (`.files/UID/`).
//!
//! Everything here reads or writes files: never on a looper (the app
//! calls it on its workers).

use std::{
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use jiff::Timestamp;
use olo_theme::Hue;

use crate::item::{self, Attachment, ToDo};

/// Where the lists are.
pub fn root() -> PathBuf {
    std::env::var_os("OLO_TODO_DIR").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| olo_xdg::data_dir().join("todo"))
}

/// A list: a folder of to-dos.
#[derive(Debug, Clone, PartialEq)]
pub struct List {
    /// Its folder's name.
    pub id: String,
    pub name: String,
    pub hue: Hue,
    /// Its sections, in order (its board's columns).
    pub sections: Vec<String>,
}

/// A to-do as kept: which list's, the file it's in, when that was last
/// changed (to tell a change made elsewhere).
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub list: String,
    pub file: PathBuf,
    pub changed: Option<SystemTime>,
    pub todo: ToDo,
}

/// Every list and every to-do in them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Book {
    pub lists: Vec<List>,
    pub items: Vec<Item>,
}

/// Colours as a vdir's `color` file has them: each hue's, as Apple's and
/// most programs' list colours are, and read back as the nearest hue.
const HEX: [(Hue, [u8; 3]); 10] = [
    (Hue::Red, [0xFF, 0x3B, 0x30]),
    (Hue::Orange, [0xFF, 0x95, 0x00]),
    (Hue::Yellow, [0xFF, 0xCC, 0x00]),
    (Hue::Green, [0x34, 0xC7, 0x59]),
    (Hue::Teal, [0x30, 0xB0, 0xC7]),
    (Hue::Blue, [0x00, 0x7A, 0xFF]),
    (Hue::Purple, [0xAF, 0x52, 0xDE]),
    (Hue::Pink, [0xFF, 0x2D, 0x55]),
    (Hue::Brown, [0xA2, 0x84, 0x5E]),
    (Hue::Gray, [0x8E, 0x8E, 0x93]),
];

pub fn hex_of(hue: Hue) -> String {
    let [r, g, b] = HEX.iter().find(|(h, _)| *h == hue).map(|(_, c)| *c).unwrap_or([0, 0x7A, 0xFF]);
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// The hue nearest a `#RRGGBB` (or `#RRGGBBAA`) colour.
pub fn hue_of(hex: &str) -> Option<Hue> {
    let hex = hex.trim().trim_start_matches('#');
    if hex.len() < 6 {
        return None;
    }
    let part = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok().map(i32::from);
    let (r, g, b) = (part(0)?, part(2)?, part(4)?);
    HEX.iter().min_by_key(|(_, c)| (r - i32::from(c[0])).pow(2) + (g - i32::from(c[1])).pow(2) + (b - i32::from(c[2])).pow(2)).map(|(h, _)| *h)
}

/// Keep a task or list visible and within one path component.
fn visible_name(name: &str, fallback: &str) -> String {
    let name = name.trim_start_matches('.');
    if name.is_empty() {
        return fallback.to_owned();
    }
    name.replace(|c: char| matches!(c, '/' | '\\') || c.is_control(), "_")
}

/// A file's name for a UID.
pub fn file_name(uid: &str) -> String {
    format!("{}.ics", visible_name(uid, "to-do"))
}

/// Pin the name before opening it. Never wait for a FIFO or open a
/// device in a list, but let a genuine task finish a leased write.
fn open_task_file(path: &Path) -> io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, open};
    use std::os::fd::AsRawFd;
    let pinned = std::fs::File::from(open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?);
    if !pinned.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file"));
    }
    std::fs::File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
}

fn read_text(path: &Path) -> String {
    open_task_file(path).and_then(io::read_to_string).map(|t| t.trim().to_owned()).unwrap_or_default()
}

/// A list's folder read: its name, colour and sections (its folder's
/// name, blue and none, where it doesn't say).
fn read_list(dir: &Path) -> Option<List> {
    let id = dir.file_name()?.to_str()?.to_owned();
    if id.starts_with('.') || !dir.is_dir() {
        return None;
    }
    let name = Some(read_text(&dir.join("displayname"))).filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone());
    let hue = hue_of(&read_text(&dir.join("color"))).unwrap_or(Hue::Blue);
    let sections = read_text(&dir.join("olo-sections")).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect();
    Some(List { id, name, hue, sections })
}

/// A to-do's file read (None: not a to-do's).
fn read_item(list: &str, path: &Path) -> Option<Item> {
    if path.extension().is_none_or(|x| x != "ics") || path.file_name()?.to_str()?.starts_with('.') {
        return None;
    }
    let file = open_task_file(path).ok()?;
    let meta = file.metadata().ok()?;
    let text = io::read_to_string(file).ok()?;
    let (todo, _) = item::read_file(&text)?;
    Some(Item { list: list.to_owned(), file: path.to_owned(), changed: meta.modified().ok(), todo })
}

impl Book {
    /// Every list under `root`, and their to-dos.
    pub fn load(root: &Path) -> Book {
        let mut book = Book::default();
        let Ok(dirs) = std::fs::read_dir(root) else { return book };
        let mut dirs: Vec<PathBuf> = dirs.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs {
            let Some(list) = read_list(&dir) else { continue };
            let Ok(files) = std::fs::read_dir(&dir) else { continue };
            book.items.extend(files.flatten().filter_map(|f| read_item(&list.id, &f.path())));
            book.lists.push(list);
        }
        book
    }

    /// What changed under `root` read again (`changed`: the paths the
    /// watch told of; a list's folder, its files, a to-do's file), and
    /// nothing else. Whether anything did change.
    pub fn refresh(&mut self, root: &Path, changed: &[PathBuf]) -> bool {
        let before = self.clone();
        for path in changed {
            let Ok(rel) = path.strip_prefix(root) else { continue };
            let parts: Vec<&str> = rel.iter().filter_map(|p| p.to_str()).collect();
            match parts.as_slice() {
                // The folder of lists itself: lists come or go.
                [] => {
                    let now: Vec<String> = std::fs::read_dir(root).into_iter().flatten().flatten().filter_map(|e| read_list(&e.path())).map(|l| l.id).collect();
                    self.lists.retain(|l| now.contains(&l.id));
                    self.items.retain(|i| now.contains(&i.list));
                    for id in now {
                        if !self.lists.iter().any(|l| l.id == id) {
                            self.reread_list(root, &id);
                        }
                    }
                }
                [id] => {
                    if root.join(id).is_dir() {
                        self.reread_list(root, id);
                    } else {
                        self.lists.retain(|l| l.id != *id);
                        self.items.retain(|i| i.list != *id);
                    }
                }
                [id, "displayname" | "color" | "olo-sections"] => {
                    if let Some(list) = read_list(&root.join(id)) {
                        match self.lists.iter_mut().find(|l| l.id == list.id) {
                            Some(l) => *l = list,
                            None => self.reread_list(root, id),
                        }
                    }
                }
                [id, file] if file.ends_with(".ics") && !file.starts_with('.') => {
                    // (A list not yet known: all of it, as it comes.)
                    if !self.lists.iter().any(|l| l.id == *id) {
                        self.reread_list(root, id);
                        continue;
                    }
                    self.items.retain(|i| i.file != *path);
                    if let Some(item) = read_item(id, path) {
                        // A rename can arrive before its old name goes.
                        // An import can also leave both names on disk.
                        self.items.retain(|i| i.list != item.list || i.todo.uid != item.todo.uid || i.file.try_exists().unwrap_or(true));
                        self.items.push(item);
                    }
                }
                _ => {}
            }
        }
        self.lists.sort_by(|a, b| a.id.cmp(&b.id));
        *self != before
    }

    fn reread_list(&mut self, root: &Path, id: &str) {
        self.lists.retain(|l| l.id != id);
        self.items.retain(|i| i.list != id);
        let dir = root.join(id);
        let Some(list) = read_list(&dir) else { return };
        let files = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        self.items.extend(files.filter_map(|f| read_item(&list.id, &f.path())));
        self.lists.push(list);
    }

    pub fn list(&self, id: &str) -> Option<&List> {
        self.lists.iter().find(|l| l.id == id)
    }

    pub fn item(&self, uid: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.todo.uid == uid)
    }
}

/// `text` written to `path` whole or not at all: to a file beside it,
/// then put in its place.
fn write_whole(path: &Path, text: &str) -> io::Result<()> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.{}.new", std::process::id()));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// A new list, called `name`, in `hue`: its folder made.
pub fn create_list(root: &Path, name: &str, hue: Hue) -> io::Result<List> {
    std::fs::create_dir_all(root)?;
    let raw = olo_calendar::event::new_uid();
    let id = format!("list-{}", &raw[..8]);
    let dir = root.join(&id);
    std::fs::create_dir(&dir)?;
    write_whole(&dir.join("displayname"), name)?;
    write_whole(&dir.join("color"), &hex_of(hue))?;
    Ok(List { id, name: name.to_owned(), hue, sections: Vec::new() })
}

/// A list's name, colour and sections written (what differs from `was`).
pub fn change_list(root: &Path, was: Option<&List>, list: &List) -> io::Result<()> {
    let dir = root.join(&list.id);
    if was.is_none_or(|w| w.name != list.name) {
        write_whole(&dir.join("displayname"), &list.name)?;
    }
    if was.is_none_or(|w| w.hue != list.hue) {
        write_whole(&dir.join("color"), &hex_of(list.hue))?;
    }
    if was.is_none_or(|w| w.sections != list.sections) {
        if list.sections.is_empty() {
            let _ = std::fs::remove_file(dir.join("olo-sections"));
        } else {
            write_whole(&dir.join("olo-sections"), &(list.sections.join("\n") + "\n"))?;
        }
    }
    Ok(())
}

/// Show the list title in the Trash. Undo and Restore use the original
/// folder name in the Trash record.
pub fn trash_list(root: &Path, id: &str) -> io::Result<PathBuf> {
    use olo_xdg::{file::rename_new, trash};
    let from = root.join(trash::check_name(id)?);
    let name = visible_name(&read_text(&from.join("displayname")), id);
    trash::move_to_trash_in(&trash::trash_dir(), &from, name, &from, || Ok(()), |src, dst| rename_new(src, dst).map_err(trash::Moved::Nowhere))
}

/// A list's folder brought back from where `trash_list` put it: never over a
/// folder that has its id now (nor from an id that isn't one name).
pub fn untrash_list(root: &Path, id: &str, from: &Path) -> io::Result<()> {
    olo_xdg::trash::check_name(id)?;
    let to = root.join(id);
    // (What is at that place in the Trash now is this list only if its
    // record says it came from here: after an Empty Trash something else
    // deleted since can have the place, and was moved in as the list.
    // Held with its record while it moves, as any put back. BUG-24.)
    let claim = olo_xdg::trash::claim(from)?;
    if claim.origin() != std::path::absolute(&to)? {
        return Err(io::Error::other("the list isn't in the Trash any more"));
    }
    olo_xdg::file::rename_new(from, &to)?;
    claim.done();
    Ok(())
}

/// The window translates these conflicts. Command line diagnostics stay
/// in English.
#[derive(Debug)]
pub enum Conflict {
    Changed,
    Occupied,
    Rescheduled,
    Repeating,
    Kept(PathBuf),
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Changed => "another program changed this to-do",
            Self::Occupied => "another to-do is already there",
            Self::Rescheduled => "the to-do was rescheduled",
            Self::Kept(path) => return write!(f, "the original file was kept as {}", path.display()),
            Self::Repeating => "a repeating to-do can’t be due before it starts",
        })
    }
}

impl std::error::Error for Conflict {}

/// Preserve a VTODO's actual readers, including a named group or person.
/// A private draft can inherit a masked ACL from the list. Chmod alone
/// would enable those grants when the old mode includes group access.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskAccess {
    uid: u32,
    gid: u32,
    mode: u32,
    acl: Option<Vec<u8>>,
}

impl TaskAccess {
    const ACL: &str = "system.posix_acl_access";

    fn read(file: &std::fs::File) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok(Self { uid: meta.uid(), gid: meta.gid(), mode: meta.mode() & 0o777, acl: Self::acl(file)? })
    }

    fn acl(file: &std::fs::File) -> io::Result<Option<Vec<u8>>> {
        use rustix::{fs::fgetxattr, io::Errno};
        let mut small = [0; 256];
        match fgetxattr(file, Self::ACL, &mut small[..]) {
            Ok(n) => Ok(Some(small[..n].to_vec())),
            Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(None),
            Err(Errno::RANGE) => {
                // Linux limits any one extended attribute to 64 KiB.
                let mut bytes = vec![0; 65536];
                let n = fgetxattr(file, Self::ACL, bytes.as_mut_slice())?;
                bytes.truncate(n);
                Ok(Some(bytes))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The draft is created privately. Give its finished bytes the
    /// original permissions before publication, or refuse the save.
    pub fn apply(&self, draft: &std::fs::File) -> io::Result<()> {
        use rustix::fs::{Gid, Uid, XattrFlags, fchown, fremovexattr, fsetxattr};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = draft.metadata()?;
        let owner = (meta.uid() != self.uid).then(|| Uid::from_raw(self.uid));
        let group = (meta.gid() != self.gid).then(|| Gid::from_raw(self.gid));
        if owner.is_some() || group.is_some() {
            fchown(draft, owner, group)?;
        }
        if let Some(acl) = &self.acl {
            fsetxattr(draft, Self::ACL, acl, XattrFlags::empty())?;
        } else if Self::acl(draft)?.is_some() {
            fremovexattr(draft, Self::ACL)?;
        }
        draft.set_permissions(std::fs::Permissions::from_mode(self.mode))?;
        Ok(())
    }
}

fn same_file(path: &Path, file: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |m: std::fs::Metadata| (m.dev(), m.ino());
    matches!((std::fs::symlink_metadata(path).map(id), file.metadata().map(id)), (Ok(a), Ok(b)) if a == b)
}

/// A reminder follows an actual rename, never a matching title or UID
/// alone. Require a birth time too, since an inode can be reused.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ReminderFile(u64, u64, u64, u32);

impl ReminderFile {
    const MOVED: &str = "user.olo.todo-move";

    fn of(file: &std::fs::File) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().ok()?;
        let born = meta.created().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        (meta.nlink() == 1).then(|| Self(meta.dev(), meta.ino(), born.as_secs(), born.subsec_nanos()))
    }

    fn from_move(self, file: &std::fs::File) -> Option<Self> {
        // Two fixed tuples of four numbers each. Copying this attribute
        // to another file can't make the copy inherit a reminder.
        let mut bytes = [0; 192];
        let n = rustix::fs::fgetxattr(file, Self::MOVED, &mut bytes[..]).ok()?;
        let [old, new]: [Self; 2] = serde_json::from_slice(&bytes[..n]).ok()?;
        (new == self).then_some(old)
    }

    /// A change of board position or attachment addresses replaces
    /// the file during a move. Bridge that rewrite until the service
    /// sees it, even if the task moves twice in quick succession.
    fn carry(original: &std::fs::File, task: &ToDo, moving: bool) -> Option<Self> {
        if !task.open() || task.remind.is_none() {
            return None;
        }
        let old = Self::of(original)?;
        old.from_move(original).or(moving.then_some(old))
    }

    fn leave(self, draft: &std::fs::File) {
        use rustix::fs::{XattrFlags, fsetxattr};
        let Some(new) = Self::of(draft) else { return };
        if let Ok(bytes) = serde_json::to_vec(&[self, new]) {
            let _ = fsetxattr(draft, Self::MOVED, &bytes, XattrFlags::empty());
        }
    }

    /// The reminder service takes the current and pre-move identities.
    /// If either check fails, let the new list alert normally.
    pub fn take(item: &Item) -> Option<(Self, Self)> {
        let file = open_task_file(&item.file).ok()?;
        if item.changed? != file.metadata().ok()?.modified().ok()? || !same_file(&item.file, &file) {
            return None;
        }
        let current = Self::of(&file)?;
        let old = current.from_move(&file);
        if old.is_some() {
            let _ = rustix::fs::fremovexattr(&file, Self::MOVED);
        }
        Some((current, old.unwrap_or(current)))
    }
}

/// Publish a rewrite of the same file we read, under the same access
/// rules. Leave an unrelated replacement and its permissions alone.
fn replace_task(path: &Path, original: &std::fs::File, text: &str, moved_alarm: Option<ReminderFile>) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use std::{io::Write, os::unix::fs::OpenOptionsExt};

    let scratch = path.with_file_name(format!(".task-{}", olo_calendar::event::new_uid()));
    let mut draft = std::fs::File::options().write(true).create_new(true).mode(0o600).open(&scratch)?;
    let mut publish = || {
        use rustix::io::Errno;
        draft.write_all(text.as_bytes())?;
        let access = TaskAccess::read(original)?;
        access.apply(&draft)?;
        if let Some(origin) = moved_alarm {
            origin.leave(&draft);
        }
        let unchanged = || TaskAccess::read(original).is_ok_and(|live| live == access) && same_file(&scratch, &draft) && same_file(path, original);
        if !unchanged() {
            return Err(io::Error::other(Conflict::Changed));
        }
        let exchange = || renameat_with(CWD, &scratch, CWD, path, RenameFlags::EXCHANGE);
        match exchange() {
            Ok(()) if same_file(&scratch, original) => {
                let _ = std::fs::remove_file(&scratch);
                Ok(())
            }
            Ok(()) => {
                if !same_file(path, &draft) || exchange().is_err() {
                    let kept = path.with_file_name(format!("task-{}.ics", olo_calendar::event::new_uid()));
                    let retained = if olo_xdg::file::rename_new(&scratch, &kept).is_ok() { kept } else { scratch.clone() };
                    return Err(io::Error::other(Conflict::Kept(retained)));
                }
                Err(io::Error::other(Conflict::Changed))
            }
            // Match the kit's fallback on file systems without exchange.
            Err(Errno::OPNOTSUPP | Errno::INVAL | Errno::NOSYS) if unchanged() => std::fs::rename(&scratch, path),
            Err(e) => Err(e.into()),
        }
    };
    let result = publish();
    if result.is_err() && same_file(&scratch, &draft) {
        let _ = std::fs::remove_file(&scratch);
    }
    result
}

/// Each Undo step keeps the old file once. The fingerprint of the
/// bytes we published lets us recognize a later edit to the same UID.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskChange {
    pub path: PathBuf,
    before: Option<String>,
    written: Option<u64>,
    moved_from: Option<String>,
    /// Only when restoring a deletion, where no current file has them.
    removed_access: Option<TaskAccess>,
}

fn revision(text: &str) -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static STATE: std::sync::LazyLock<RandomState> = std::sync::LazyLock::new(RandomState::new);
    STATE.hash_one(text)
}

/// Create a to-do, returning its file.
pub fn create(root: &Path, list: &str, todo: &ToDo) -> io::Result<PathBuf> {
    create_with_undo(root, list, todo).map(|saved| saved.path)
}

pub fn create_with_undo(root: &Path, list: &str, todo: &ToDo) -> io::Result<TaskChange> {
    let path = root.join(list).join(file_name(&todo.uid));
    let text = item::new_file(todo, Timestamp::now());
    publish(&path, &text)?;
    Ok(TaskChange { path, before: None, written: Some(revision(&text)), moved_from: None, removed_access: None })
}

fn publish(path: &Path, text: &str) -> io::Result<()> {
    olo_xdg::new_file(path, text.as_bytes()).map_err(|e| if e.kind() == io::ErrorKind::AlreadyExists { io::Error::new(e.kind(), Conflict::Occupied) } else { e })
}

fn current(item: &Item) -> io::Result<(String, ToDo, Vec<olo_calendar::ical::Component>, std::fs::File)> {
    use std::io::Read;
    let mut source = open_task_file(&item.file)?;
    let mut text = String::new();
    source.read_to_string(&mut text)?;
    let (now, calendars) = item::read_file(&text).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no to-do in the file"))?;
    if now.uid != item.todo.uid {
        return Err(io::Error::other(Conflict::Changed));
    }
    Ok((text, now, calendars, source))
}

/// `item`'s to-do changed to `todo`: its file read again (another
/// program may have changed it), the change written into it, and what it
/// held before given back (for undo).
pub fn change(item: &Item, todo: &ToDo) -> io::Result<String> {
    save_edit(item, todo).map(|(old, _)| old)
}

pub fn change_with_undo(item: &Item, todo: &ToDo) -> io::Result<TaskChange> {
    let (before, written) = save_edit(item, todo)?;
    Ok(TaskChange { path: item.file.clone(), before: Some(before), written: Some(revision(&written)), moved_from: None, removed_access: None })
}

fn save_edit(item: &Item, todo: &ToDo) -> io::Result<(String, String)> {
    let (text, now, mut calendars, source) = current(item)?;
    if todo.open() != item.todo.open() && (now.due != item.todo.due || now.remind != item.todo.remind) {
        return Err(io::Error::other(Conflict::Rescheduled));
    }
    let mut changed = todo.clone();
    // (What this change didn't touch, as the file has it now.)
    merge_untouched(&item.todo, &now, &mut changed);
    let task =
        calendars.iter_mut().flat_map(|c| &mut c.children).find(|c| c.name == "VTODO" && c.text("UID").as_deref() == Some(now.uid.as_str())).ok_or_else(|| io::Error::other(Conflict::Changed))?;
    // Ordinary tasks may lose an obsolete start when moved earlier.
    // On an imported series that start anchors every occurrence.
    if changed.due != now.due
        && (task.get("RRULE").is_some() || task.get("RDATE").is_some())
        && let (Some(due), Some(start)) = (&changed.due, task.get("DTSTART").and_then(olo_calendar::event::When::read))
        && start.moment(&jiff::tz::TimeZone::UTC) > due.moment(&jiff::tz::TimeZone::UTC)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, Conflict::Repeating));
    }
    changed.write_into(Some(&now), task, Timestamp::now());
    let new = calendars.iter().map(|c| c.write()).collect::<String>();
    replace_task(&item.file, &source, &new, ReminderFile::carry(&source, &changed, false))?;
    Ok((text, new))
}

/// `changed` was made from `was`; the file now has `now`: what `changed`
/// left as it was takes the file's (a change made elsewhere since it was
/// read survives this one).
fn merge_untouched(was: &ToDo, now: &ToDo, changed: &mut ToDo) {
    macro_rules! keep {
        ($($f:ident),*) => {$(if changed.$f == was.$f { changed.$f = now.$f.clone(); })*};
    }
    keep!(title, notes, status, done_at, due, remind, section, order, attachments);
}

/// A file's text put back as it was (undo).
pub fn put_back(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_whole(path, text)
}

/// Claim a name in the task's own list. A stale selection must not move
/// or delete another program's file, even if its contents are identical.
fn with_task(path: &Path, source: &std::fs::File, text: &str, finish: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    use olo_xdg::file::rename_new;
    use std::os::unix::fs::FileExt;
    let changed = || io::Error::other(Conflict::Changed);
    if !same_file(path, source) {
        return Err(changed());
    }
    // If interrupted, leave the task discoverable in its original list.
    let spare = path.with_file_name(format!("task-{}.ics", olo_calendar::event::new_uid()));
    rename_new(path, &spare)?;
    let commit = || {
        if !same_file(&spare, source) {
            return Err(changed());
        }
        // Read the open file, never a replacement such as a pipe.
        let mut buffer = [0; 8192];
        let mut at = 0;
        for bytes in text.as_bytes().chunks(buffer.len()) {
            source.read_exact_at(&mut buffer[..bytes.len()], at)?;
            if &buffer[..bytes.len()] != bytes {
                return Err(changed());
            }
            at += bytes.len() as u64;
        }
        if source.read_at(&mut buffer[..1], at)? != 0 || !same_file(&spare, source) {
            return Err(changed());
        }
        finish(&spare)
    };
    if let Err(e) = commit() {
        rename_new(&spare, path).map_err(|_| io::Error::other(Conflict::Kept(spare)))?;
        return Err(e);
    }
    Ok(())
}

/// A to-do's file removed: what it held (for undo). Its attached files
/// stay until it's gone for good (`sweep`).
pub fn remove(item: &Item) -> io::Result<String> {
    let (text, _, _, source) = current(item)?;
    with_task(&item.file, &source, &text, |file| std::fs::remove_file(file))?;
    Ok(text)
}

pub fn remove_with_undo(item: &Item) -> io::Result<TaskChange> {
    let (text, _, _, source) = current(item)?;
    let access = TaskAccess::read(&source)?;
    with_task(&item.file, &source, &text, |file| std::fs::remove_file(file))?;
    Ok(TaskChange { path: item.file.clone(), before: Some(text), written: None, moved_from: None, removed_access: Some(access) })
}

impl TaskChange {
    pub fn moved_from(&self) -> Option<&str> {
        self.moved_from.as_deref()
    }

    /// Restore the previous task and return the inverse step for Redo.
    /// For an existing file, apply the change only to the version read
    /// here. The window uses the kit’s checked save for an edit.
    pub fn undo(self, root: &Path, apply: impl FnOnce(&Path, Option<&std::fs::Metadata>, Option<&str>, &TaskAccess) -> io::Result<()>) -> io::Result<Self> {
        use std::io::Read;
        let Self { path, before, written, moved_from, removed_access } = self;
        let dir = path.parent().ok_or_else(|| io::Error::other(Conflict::Changed))?;
        let list = dir.file_name().and_then(|s| s.to_str()).ok_or_else(|| io::Error::other(Conflict::Changed))?;
        if let Some(from) = moved_from {
            let text = before.ok_or_else(|| io::Error::other(Conflict::Changed))?;
            let (old, _) = item::read_file(&text).ok_or_else(|| io::Error::other(Conflict::Changed))?;
            let position = Some((old.section.clone(), old.order));
            let item = Item { file: path.clone(), list: list.to_owned(), todo: old, changed: None };
            return move_task(root, &item, &from, position, written.map(|hash| (hash, text)));
        }
        let (current, access) = if let Some(version) = written {
            let mut file = open_task_file(&path)?;
            let meta = file.metadata()?;
            let mut current = String::new();
            file.read_to_string(&mut current)?;
            if revision(&current) != version {
                return Err(io::Error::other(Conflict::Changed));
            }
            let access = TaskAccess::read(&file)?;
            apply(&path, Some(&meta), before.as_deref(), &access)?;
            (Some(current), before.is_none().then_some(access))
        } else {
            let old = before.as_deref().ok_or_else(|| io::Error::other(Conflict::Changed))?;
            // Undo Delete puts back this exact name with a no-replace
            // save. An imported copy under another name can stay.
            if path.try_exists()? {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, Conflict::Occupied));
            }
            let access = removed_access.ok_or_else(|| io::Error::other(Conflict::Changed))?;
            apply(&path, None, Some(old), &access)?;
            (None, None)
        };
        Ok(Self { path, before: current, written: before.as_deref().map(revision), moved_from: None, removed_access: access })
    }
}

/// Check both lists before moving a shared folder of attachments.
/// A vdir can keep the same UID under two distinct file names.
fn check_move(dir: &Path, list: &str, name: &Path, uid: &str, source: bool) -> io::Result<()> {
    let key = file_name(uid);
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if source && path == name {
            continue;
        }
        if path == name || read_item(list, &path).is_some_and(|i| file_name(&i.todo.uid).trim_end_matches(".ics") == key.trim_end_matches(".ics")) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, Conflict::Occupied));
        }
    }
    Ok(())
}

/// Move a task and its files without changing its board position.
pub fn move_to(root: &Path, item: &Item, list: &str) -> io::Result<PathBuf> {
    move_task(root, item, list, None, None).map(|saved| saved.path)
}

/// Move a task to another list's board, keeping the change for Undo.
pub fn move_into(root: &Path, item: &Item, list: &str, section: Option<String>, order: i64) -> io::Result<TaskChange> {
    move_task(root, item, list, Some((section, order)), None)
}

fn move_task(root: &Path, item: &Item, list: &str, position: Option<(Option<String>, i64)>, restore: Option<(u64, String)>) -> io::Result<TaskChange> {
    use olo_xdg::file::rename_new;
    let dir = root.join(list);
    if restore.is_none() {
        std::fs::create_dir_all(&dir)?;
    }
    let to = dir.join(item.file.file_name().unwrap_or_default());
    check_move(&dir, list, &to, &item.todo.uid, false)?;

    let (text, now, mut calendars, source) = current(item)?;
    let mut changed = now.clone();
    if let Some((section, order)) = position {
        changed.section = section;
        changed.order = order;
    }
    let files = files_dir(root, &item.list, &now.uid);
    let there = files_dir(root, list, &now.uid);
    let attached = files.try_exists()?;
    let task =
        calendars.iter_mut().flat_map(|c| &mut c.children).find(|c| c.name == "VTODO" && c.text("UID").as_deref() == Some(now.uid.as_str())).ok_or_else(|| io::Error::other("the to-do changed"))?;
    let mut rewrite = changed != now;
    if attached {
        check_move(&root.join(&item.list), &item.list, &item.file, &now.uid, true)?;
        // Keep the order and parameters of ATTACH lines. Only addresses
        // inside this task's own folder follow the move.
        let old = format!("{}/", item::file_uri(&files));
        let new = item::file_uri(&there);
        for line in task.lines.iter_mut().filter(|l| l.name == "ATTACH") {
            if let Some(name) = line.value.strip_prefix(&old) {
                line.value = format!("{new}/{name}");
                rewrite = true;
            }
        }
        std::fs::create_dir_all(dir.join(".files"))?;
        rename_new(&files, &there)?;
    }
    // Back through a series of our own edits, restore the exact previous
    // bytes. If another program edited the task since the move, keep those
    // edits and change only the position and the attached file addresses.
    let updated = if let Some((version, old)) = restore
        && revision(&text) == version
    {
        Some(old)
    } else if rewrite {
        changed.write_into(Some(&now), task, Timestamp::now());
        Some(calendars.iter().map(|c| c.write()).collect::<String>())
    } else {
        None
    };
    let written = revision(updated.as_deref().unwrap_or(&text));
    let move_file = || {
        with_task(&item.file, &source, &text, |file| rename_new(file, &to))?;
        let save = || {
            if !same_file(&to, &source) {
                return Err(io::Error::other(Conflict::Changed));
            }
            if let Some(updated) = updated {
                replace_task(&to, &source, &updated, ReminderFile::carry(&source, &now, true))?;
            }
            Ok(())
        };
        if let Err(e) = save() {
            if same_file(&to, &source) {
                rename_new(&to, &item.file).map_err(|_| io::Error::other(Conflict::Kept(to.clone())))?;
            }
            return Err(e);
        }
        Ok(())
    };
    if let Err(e) = move_file() {
        if attached {
            rename_new(&there, &files)?;
        }
        return Err(e);
    }
    Ok(TaskChange { path: to, before: Some(text), written: Some(written), moved_from: Some(item.list.clone()), removed_access: None })
}

/// Where a to-do's attached files are kept.
pub fn files_dir(root: &Path, list: &str, uid: &str) -> PathBuf {
    root.join(list).join(".files").join(file_name(uid).trim_end_matches(".ics"))
}

/// `file` attached to a to-do: copied into its list's keeping (a picture
/// pasted, a file dropped: the to-do keeps it, wherever the original
/// goes), under a name no other of its files has.
pub fn attach(root: &Path, list: &str, uid: &str, file: &Path, mime: Option<&str>) -> io::Result<Attachment> {
    let dir = files_dir(root, list, uid);
    std::fs::create_dir_all(&dir)?;
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let to = olo_xdg::trash::copy_new(file, &dir, &name)?;
    let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name);
    Ok(Attachment { uri: item::file_uri(&to), name, mime: mime.map(str::to_owned) })
}

/// Bytes attached as a file called `name` (a picture pasted).
pub fn attach_bytes(root: &Path, list: &str, uid: &str, name: &str, bytes: &[u8], mime: Option<&str>) -> io::Result<Attachment> {
    let dir = files_dir(root, list, uid);
    std::fs::create_dir_all(&dir)?;
    let to = olo_xdg::trash::write_new(&dir, name, bytes)?;
    let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| name.to_owned());
    Ok(Attachment { uri: item::file_uri(&to), name, mime: mime.map(str::to_owned) })
}

/// Attached files no to-do holds any more (one removed, an attachment
/// taken off) removed: run now and then, not as they go, so undo can put
/// them back.
pub fn sweep(root: &Path, book: &Book) {
    for list in &book.lists {
        let dir = root.join(&list.id).join(".files");
        let Ok(uids) = std::fs::read_dir(&dir) else { continue };
        for entry in uids.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let held: Vec<&Attachment> = book.items.iter().filter(|i| i.list == list.id && file_name(&i.todo.uid).trim_end_matches(".ics") == name).flat_map(|i| &i.todo.attachments).collect();
            let Ok(files) = std::fs::read_dir(entry.path()) else { continue };
            for f in files.flatten() {
                let uri = item::file_uri(&f.path());
                if !held.iter().any(|a| a.uri == uri) {
                    let _ = std::fs::remove_file(f.path());
                }
            }
            let _ = std::fs::remove_dir(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Undoing a list's deletion brings back that list and nothing else:
    /// after the Trash was emptied, whatever was deleted since and has the
    /// list's old place there stays where it is (it was moved in as the
    /// list). A list still there comes back, its record gone. (BUG-24.)
    #[test]
    fn undoing_a_lists_deletion_takes_only_that_list() {
        use olo_xdg::trash::{Moved, move_to_trash_in};
        let folder = crate::test_dir::new("olo-todo-untrash-");
        let dir = folder.path();
        let (root, trash, elsewhere) = (dir.join("todo"), dir.join("Trash"), dir.join("elsewhere"));
        let trash_it = |from: &Path| move_to_trash_in(&trash, from, "home", from, || Ok(()), |f, t| olo_xdg::file::rename_new(f, t).map_err(Moved::Nowhere)).unwrap();
        for at in [&root, &elsewhere] {
            std::fs::create_dir_all(at.join("home")).unwrap();
        }
        std::fs::write(root.join("home/a.ics"), "a to-do").unwrap();
        std::fs::write(elsewhere.join("home/photo.jpg"), "someone's").unwrap();

        // (Deleted, and brought back.)
        let went = trash_it(&root.join("home"));
        untrash_list(&root, "home", &went).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("home/a.ics")).unwrap(), "a to-do");
        assert!(std::fs::read_dir(trash.join("info")).unwrap().next().is_none(), "its record is gone");

        // (Deleted, the Trash emptied, and something else called "home" deleted since.)
        let went = trash_it(&root.join("home"));
        std::fs::remove_dir_all(&went).unwrap();
        std::fs::remove_file(trash.join("info/home.trashinfo")).unwrap();
        assert_eq!(trash_it(&elsewhere.join("home")), went, "the place is taken again");
        assert!(untrash_list(&root, "home", &went).is_err());
        assert!(!root.join("home").exists(), "nothing was moved in as the list");
        assert_eq!(std::fs::read_to_string(went.join("photo.jpg")).unwrap(), "someone's");
        assert!(trash.join("info/home.trashinfo").exists(), "and its record is its own still");
    }

    #[test]
    fn colours_as_a_vdir_has_them() {
        for (hue, _) in HEX {
            assert_eq!(hue_of(&hex_of(hue)), Some(hue));
        }
        // Another program's own red, and a colour with its alpha.
        assert_eq!(hue_of("#E0303A"), Some(Hue::Red));
        assert_eq!(hue_of("#1BADF8FF"), Some(Hue::Teal));
        assert_eq!(hue_of("nonsense"), None);
    }

    #[test]
    fn lists_and_to_dos_kept_and_followed() {
        let folder = crate::test_dir::new("olo-todo-kept-");
        let root = folder.path().to_owned();
        let home = create_list(&root, "Home", Hue::Green).unwrap();
        let mut todo = ToDo::new("one@olo", "Fix the gate");
        todo.order = 10;
        let file = create(&root, &home.id, &todo).unwrap();
        assert_eq!(file, root.join(&home.id).join("one@olo.ics"));
        let mut book = Book::load(&root);
        assert_eq!(book.lists, vec![home.clone()]);
        assert_eq!(book.items.len(), 1);
        assert_eq!(book.items[0].todo.title, "Fix the gate");

        // Changed elsewhere (another program), then here: both kept.
        let item = book.items[0].clone();
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace("SUMMARY:Fix the gate", "SUMMARY:Fix the garden gate")).unwrap();
        let mut done = item.todo.clone();
        done.status = crate::item::Status::Done;
        let before = change(&item, &done).unwrap();
        assert!(before.contains("Fix the garden gate"));
        assert!(book.refresh(&root, std::slice::from_ref(&file)));
        assert_eq!(book.items[0].todo.title, "Fix the garden gate");
        assert_eq!(book.items[0].todo.status, crate::item::Status::Done);

        // Sections, a new list, a move between them.
        let mut list = home.clone();
        list.sections = vec!["To Do".into(), "Doing".into()];
        change_list(&root, Some(&home), &list).unwrap();
        assert!(book.refresh(&root, &[root.join(&home.id).join("olo-sections")]));
        assert_eq!(book.list(&home.id).unwrap().sections, ["To Do", "Doing"]);
        let work = create_list(&root, "Work", Hue::Blue).unwrap();
        let moved = move_to(&root, &book.items[0], &work.id).unwrap();
        assert!(book.refresh(&root, &[root.clone(), file.clone(), moved.clone()]));
        assert_eq!(book.items.len(), 1);
        assert_eq!(book.items[0].list, work.id);
        assert_eq!(book, Book::load(&root));

        // Removed, and put back.
        let item = book.items[0].clone();
        let text = remove(&item).unwrap();
        assert!(book.refresh(&root, std::slice::from_ref(&item.file)));
        assert!(book.items.is_empty());
        put_back(&item.file, &text).unwrap();
        assert!(book.refresh(&root, std::slice::from_ref(&item.file)));
        assert_eq!(book.items.len(), 1);
    }

    #[test]
    fn an_earlier_due_cannot_erase_a_repeating_tasks_start() {
        use olo_calendar::event::When;
        let folder = crate::test_dir::new("olo-todo-repeating-");
        let root = folder.path();
        let list = create_list(root, "Work", Hue::Blue).unwrap();
        let path = root.join(&list.id).join("daily.ics");
        let start = "DTSTART;VALUE=DATE:20261119";
        let rule = "RRULE:FREQ=DAILY;COUNT=4";
        let text =
            format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:check\r\nSUMMARY:Check in\r\n{start}\r\nDUE;VALUE=DATE:20261120\r\n{rule}\r\nX-OTHER:kept\r\nEND:VTODO\r\nEND:VCALENDAR\r\n");
        std::fs::write(&path, &text).unwrap();
        let before = Book::load(root).items.remove(0);
        let mut task = before.todo.clone();
        task.due = Some(When::Date(jiff::civil::date(2026, 11, 18)));
        assert!(change(&before, &task).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        task.due = Some(When::Date(jiff::civil::date(2026, 11, 21)));
        change(&before, &task).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        for field in [start, rule, "DUE;VALUE=DATE:20261121", "X-OTHER:kept"] {
            assert!(after.contains(field), "{field} missing from {after}");
        }
    }

    #[test]
    fn a_checkoff_cannot_complete_a_rescheduled_task() {
        use olo_calendar::event::When;
        let folder = crate::test_dir::new("olo-todo-reschedule-");
        let root = folder.path();
        let mut task = ToDo::new("call", "Call Alex");
        task.due = Some(When::Date(jiff::civil::date(2026, 11, 18)));
        let list = create_list(root, "Work", Hue::Blue).unwrap();
        create(root, &list.id, &task).unwrap();
        let before = Book::load(root).items.remove(0);
        task.due = Some(When::Date(jiff::civil::date(2026, 11, 19)));
        change(&before, &task).unwrap();
        let mut done = before.todo.clone();
        done.status = crate::Status::Done;
        done.done_at = Some(Timestamp::now());
        assert!(change(&before, &done).is_err());
        let now = Book::load(root).items.remove(0);
        assert_eq!(now.todo.due, task.due);
        assert!(now.todo.open());
    }

    #[test]
    fn moving_through_a_linked_list_keeps_a_replacement_task_link_intact() {
        use std::os::unix::fs::symlink;
        let folder = crate::test_dir::new("olo-todo-links-");
        let root = folder.path().join("lists");
        let originals = folder.path().join("home");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(&originals).unwrap();
        symlink(&originals, root.join("Home")).unwrap();
        let mut task = ToDo::new("one", "Order prints");
        task.attachments.push(attach_bytes(&root, "Home", "one", "format.txt", b"A4", None).unwrap());
        let path = create(&root, "Home", &task).unwrap();
        let selected = Book::load(&root).items.remove(0);
        let target = folder.path().join("other.ics");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::rename(&path, &target).unwrap();
        symlink(&target, &path).unwrap();

        assert!(move_to(&root, &selected, "Work").is_err());
        assert_eq!(std::fs::read_link(&path).unwrap(), target);
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
        assert_eq!(std::fs::read(task.attachments[0].path().unwrap()).unwrap(), b"A4");
        assert!(!root.join("Work/one.ics").is_symlink());
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&target, &path).unwrap();

        // A link to a whole list is a valid place to keep tasks.
        let moved = move_to(&root, &selected, "Work").unwrap();
        assert!(moved.exists());
        assert!(root.join("Home").is_symlink());
        assert_eq!(std::fs::read(files_dir(&root, "Work", "one").join("format.txt")).unwrap(), b"A4");
    }

    #[test]
    fn a_delete_or_move_cannot_take_a_replacement_task() {
        let folder = crate::test_dir::new("olo-todo-other-");
        let root = folder.path();
        let list = create_list(root, "Work", Hue::Blue).unwrap();
        let to = create_list(root, "Home", Hue::Green).unwrap();
        let file = create(root, &list.id, &ToDo::new("first", "One")).unwrap();
        let old = Book::load(root).items.remove(0);
        let replacement = item::new_file(&ToDo::new("second", "Two"), Timestamp::now());
        std::fs::write(&file, &replacement).unwrap();
        assert!(remove(&old).is_err());
        assert!(move_to(root, &old, &to.id).is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), replacement);
    }

    #[test]
    fn a_move_with_an_attachment_conflict_keeps_the_original_intact() {
        let folder = crate::test_dir::new("olo-todo-conflict-");
        let root = folder.path();
        let from = create_list(root, "Work", Hue::Blue).unwrap();
        let to = create_list(root, "Home", Hue::Green).unwrap();
        let mut todo = ToDo::new("one", "Order prints");
        let file = attach_bytes(root, &from.id, &todo.uid, "size.txt", b"A4", None).unwrap();
        let other = attach_bytes(root, &to.id, &todo.uid, "size.txt", b"A3", None).unwrap();
        todo.attachments.push(file.clone());
        let path = create(root, &from.id, &todo).unwrap();
        let old = Book::load(root).items.remove(0);
        assert!(move_to(root, &old, &to.id).is_err());
        assert!(path.exists());
        assert_eq!(std::fs::read(file.path().unwrap()).unwrap(), b"A4");
        assert_eq!(std::fs::read(other.path().unwrap()).unwrap(), b"A3");
    }

    #[test]
    fn a_move_cannot_take_a_second_tasks_attachments_in_the_same_list() {
        let folder = crate::test_dir::new("olo-todo-shared-files-");
        let root = folder.path();
        let mut first = ToDo::new("order", "Order prints");
        first.attachments.push(attach_bytes(root, "Home", "order", "prints.txt", b"prints", None).unwrap());
        let path = create(root, "Home", &first).unwrap();
        let task = Book::load(root).items.remove(0);
        let mut other = ToDo::new("order", "Order cards");
        other.attachments.push(attach_bytes(root, "Home", "order", "cards.txt", b"cards", None).unwrap());
        let sibling = root.join("Home/imported.ics");
        std::fs::write(&sibling, item::new_file(&other, Timestamp::now())).unwrap();
        assert!(move_to(root, &task, "Work").is_err());
        assert!(path.is_file() && sibling.is_file() && !root.join("Work/order.ics").exists());
        let files = files_dir(root, "Home", "order");
        assert_eq!(std::fs::read(files.join("prints.txt")).unwrap(), b"prints");
        assert_eq!(std::fs::read(files.join("cards.txt")).unwrap(), b"cards");
        remove(&task).unwrap();
        let remaining = Book::load(root);
        sweep(root, &remaining);
        assert_eq!(remaining.items.len(), 1);
        assert_eq!(remaining.items[0].file, sibling);
        assert_eq!(std::fs::read(files.join("cards.txt")).unwrap(), b"cards");
    }

    #[test]
    fn a_move_cannot_mask_another_file_with_the_same_uid() {
        let folder = crate::test_dir::new("olo-todo-same-uid-");
        let root = folder.path();
        let from = create_list(root, "Home", Hue::Green).unwrap();
        let to = create_list(root, "Work", Hue::Blue).unwrap();
        let first = create(root, &from.id, &ToDo::new("one", "Call Alex")).unwrap();
        let task = Book::load(root).items.remove(0);
        let other = root.join(&to.id).join("import.ics");
        let text = item::new_file(&ToDo::new("one", "Pick up bread"), Timestamp::now());
        std::fs::write(&other, &text).unwrap();
        assert!(move_to(root, &task, &to.id).is_err());
        assert!(first.exists());
        assert_eq!(std::fs::read_to_string(other).unwrap(), text);
    }

    #[test]
    fn a_move_only_rewrites_links_below_the_tasks_own_folder() {
        let folder = crate::test_dir::new("olo-todo-links-");
        let root = folder.path();
        let from = create_list(root, "Home", Hue::Green).unwrap();
        let to = create_list(root, "Work", Hue::Blue).unwrap();
        let mut task = ToDo::new("one", "Order prints");
        task.attachments.push(attach_bytes(root, &from.id, "one", "size.txt", b"A4", None).unwrap());
        let shared = attach_bytes(root, &from.id, "one-more", "size.txt", b"A5", None).unwrap();
        task.attachments.push(shared.clone());
        create(root, &from.id, &task).unwrap();
        move_to(root, &Book::load(root).items[0], &to.id).unwrap();
        let moved = Book::load(root).items.remove(0);
        assert_eq!(moved.todo.attachments[1], shared);
    }

    #[test]
    fn files_attached_go_with_their_to_do() {
        let folder = crate::test_dir::new("olo-todo-attached-");
        let root = folder.path().to_owned();
        let home = create_list(&root, "Home", Hue::Green).unwrap();
        let mut todo = ToDo::new("two@olo", "Frame the print");
        create(&root, &home.id, &todo).unwrap();
        let picture = root.join("print.png");
        std::fs::write(&picture, b"not really a png").unwrap();
        let a = attach(&root, &home.id, &todo.uid, &picture, Some("image/png")).unwrap();
        // A second of the same name doesn't take the first's place.
        let b = attach(&root, &home.id, &todo.uid, &picture, Some("image/png")).unwrap();
        assert_ne!(a.uri, b.uri);
        let book = Book::load(&root);
        let item = book.items[0].clone();
        todo.attachments = vec![a.clone(), b.clone()];
        change(&item, &todo).unwrap();
        let book = Book::load(&root);
        let work = create_list(&root, "Work", Hue::Blue).unwrap();
        let moved = move_to(&root, &book.items[0], &work.id).unwrap();
        let book = Book::load(&root);
        let there = &book.items[0].todo.attachments;
        assert!(there.iter().all(|a| a.path().unwrap().exists()), "{there:?}");
        assert!(moved.exists());
        // One taken off: swept, the other kept.
        let mut fewer = book.items[0].todo.clone();
        fewer.attachments.truncate(1);
        change(&book.items[0], &fewer).unwrap();
        let book = Book::load(&root);
        sweep(&root, &book);
        let kept = &book.items[0].todo.attachments;
        assert_eq!(kept.len(), 1);
        assert!(kept[0].path().unwrap().exists());
        assert_eq!(std::fs::read_dir(files_dir(&root, &work.id, "two@olo")).unwrap().count(), 1);
    }
}

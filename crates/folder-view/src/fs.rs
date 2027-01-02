//! Files as Tracker sees them: entries with a kind and an icon, plus the
//! operations (trash, copy, move, rename, open) behind its menus.

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, SystemTime},
};

use olo_kit::SharedString;
use olo_kit_base::files::display_basename;
use olo_xdg::{mime, open as opener};

use crate::remote::HostState;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
    /// A link whose target is gone (deleted, moved, on a disk that isn't
    /// there): nothing to measure or open. Its Kind says "Broken Link",
    /// its Size nothing, and opening it says why it can't be (it showed
    /// the length of the target's name as its size, and opened an empty
    /// StyledEdit window: QA, 2026-11-28).
    pub broken: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mode: u32,
    pub kind: Kind,
    /// The icon of the Olo application this program (or a link to it)
    /// is.
    pub app_icon: Option<&'static str>,
    /// Tracker shows the final name of a Browser or Chrome download and
    /// its progress when the file has `olo_kit_base::files::EXPECTED_SIZE`.
    pub downloading: Option<Option<u64>>,
    /// A link leading out of what the view may show (an Olo Agent Armada
    /// host's home, `armada://`), with where it says it leads: drawn as a
    /// broken link is ([`Entry::broken`] is set: nothing here to measure,
    /// follow or open), its Kind "Link to /etc".
    pub leads_out: Option<String>,
    /// Device and file numbers from the listing, when available. A link
    /// has its own identity even when it still points at the same file.
    pub ident: Option<(u64, u64)>,
    /// The application it starts, when it is a launcher (a `.desktop`
    /// file on this computer). Views show that application's name and
    /// icon, and opening the item starts it (`launchers`).
    pub launcher: Option<std::sync::Arc<crate::launchers::Launcher>>,
    /// Its texts in a list, made when it's first drawn.
    pub shown: Shown,
}

/// What a list shows of an [`Entry`] (its name, Size, Modified and
/// Kind), made the first time it's drawn and kept with it: a list drawn
/// again (a live resize, a theme) doesn't format them again; and what it
/// is, as a number (`Entry::look`), worked out the first time a view
/// asks whether it changed. An item changed on disk comes as a new
/// entry, so they're never stale. (Allocated on demand: most entries
/// never show.)
#[derive(Clone, Default)]
pub struct Shown {
    // The column preview and Get Info can draw straight from the
    // listing, even when the item's disk has stopped answering.
    pub(crate) created: Option<SystemTime>,
    source: ListingSource,
    /// Pictures, videos and projects can change without a new file date.
    pub thumbnail: u64,
    texts: std::sync::OnceLock<std::sync::Arc<ShownTexts>>,
    look: std::sync::OnceLock<u64>,
}

// Only local files need launcher settings and a link path. Keep the
// Rex endpoint and change time inline in the same enum instead of
// allocating a separate record for each file.
#[derive(Clone)]
enum ListingSource {
    Local { link: Option<std::sync::Arc<PathBuf>>, apps: u64, seconds: i64, nanos: u32 },
    Rex { endpoint: std::sync::Arc<str>, seconds: i64, nanos: u32 },
    RexWithoutTime(std::sync::Arc<str>),
}

impl Default for ListingSource {
    fn default() -> Self {
        Self::Local { link: None, apps: 0, seconds: 0, nanos: u32::MAX }
    }
}

/// One regular file on a FUSE mount that supplies no creation time.
/// The number can change between the rename and the folder listing.
/// This observation is for selection only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuseFile {
    device: u64,
    mode: u32,
    size: u64,
    modified: Option<SystemTime>,
    changed: (i64, u32),
}

impl FuseFile {
    pub fn after_rename(meta: fs::Metadata) -> Box<Self> {
        Box::new(Self { device: meta.dev(), mode: meta.mode(), size: meta.len(), modified: meta.modified().ok(), changed: (meta.ctime(), meta.ctime_nsec() as u32) })
    }

    pub fn matches(&self, entry: &Entry) -> bool {
        matches!(entry.shown.source, ListingSource::Local { seconds, nanos, .. } if self.changed == (seconds, nanos))
            && entry.ident.is_some_and(|(dev, ino)| dev == self.device && ino != 0)
            && !entry.is_link
            && self.mode & libc::S_IFMT == libc::S_IFREG
            && entry.mode == self.mode
            && entry.size == self.size
            && self.modified.is_some()
            && entry.modified == self.modified
            && entry.shown.created.is_none()
    }
}

pub struct ShownTexts {
    /// Its label on one line (a line break a space), as every view draws
    /// it.
    pub name: SharedString,
    pub size: SharedString,
    modified: olo_sync::Mutex<Option<Modified>>,
    pub kind: SharedString,
}

struct Modified {
    format: (&'static str, bool),
    text: SharedString,
}

/// Drawing the entry may fill its text and layout caches.
impl PartialEq for Shown {
    fn eq(&self, other: &Shown) -> bool {
        self.created == other.created && self.link() == other.link() && self.thumbnail == other.thumbnail && self.rex_endpoint() == other.rex_endpoint() && self.rex_changed() == other.rex_changed()
    }
}

impl std::fmt::Debug for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Shown")
    }
}

// Browser adds the download ID and a UUID to keep concurrent transfers
// apart. A .download suffix alone can belong to an ordinary file.
fn download_name(name: &str) -> Option<&str> {
    if let Some(done) = name.strip_suffix(olo_kit_base::files::DOWNLOADING) {
        return (!done.is_empty()).then_some(done);
    }
    let (stem, uuid) = name.strip_suffix(".download")?.rsplit_once('.')?;
    let (done, id) = stem.rsplit_once('.')?;
    if done.is_empty() || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || uuid.len() != 36 {
        return None;
    }
    for (i, b) in uuid.bytes().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(done)
}

impl Shown {
    /// Keep the endpoint and the directory entry's own change time
    /// from this Rex listing. Never use the target's time for a link.
    pub fn set_rex_source(&mut self, endpoint: Option<std::sync::Arc<str>>, changed: Option<(i64, u32)>) {
        self.source = match (endpoint, changed) {
            (Some(endpoint), Some((seconds, nanos))) => ListingSource::Rex { endpoint, seconds, nanos },
            (Some(endpoint), None) => ListingSource::RexWithoutTime(endpoint),
            (None, _) => ListingSource::default(),
        };
    }

    pub(crate) fn rex_endpoint(&self) -> Option<&std::sync::Arc<str>> {
        match &self.source {
            ListingSource::Rex { endpoint, .. } | ListingSource::RexWithoutTime(endpoint) => Some(endpoint),
            ListingSource::Local { .. } => None,
        }
    }

    pub(crate) fn rex_changed(&self) -> Option<(i64, u32)> {
        match &self.source {
            ListingSource::Rex { seconds, nanos, .. } => Some((*seconds, *nanos)),
            _ => None,
        }
    }

    pub(crate) fn link(&self) -> Option<&Path> {
        match &self.source {
            ListingSource::Local { link, .. } => link.as_deref().map(PathBuf::as_path),
            _ => None,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.texts.take();
        self.look.take();
    }
}

impl Entry {
    /// A menu can still hold an entry from before OTalk was turned off.
    pub fn active_launcher(&self) -> Option<&crate::launchers::Launcher> {
        self.launcher.as_deref().filter(|l| !l.entry.is_otalk() || olo_xdg::experimental::otalk_enabled())
    }

    /// What it is, as a number that differs from another entry's when
    /// anything a view shows of it from its own fields does (its path,
    /// size, date, kind, whether it's a link or a download): hashed once
    /// (`folder::row_key` adds what can change about it, its icon and
    /// mark).
    pub fn look(&self) -> u64 {
        *self.shown.look.get_or_init(|| {
            // (A launcher's program can be removed or installed while
            // the launcher's file stays the same.)
            let missing = self.launcher.as_ref().map(|l| (l.missing.is_some(), &l.label));
            olo_kit::style::key((&self.path, self.is_link, self.broken, &self.leads_out, self.size, self.modified, self.kind.name(), self.downloading, missing, self.shown.thumbnail))
        })
    }

    /// Its texts as shown, made the first time they're asked for.
    pub fn shown(&self) -> &ShownTexts {
        self.shown.texts.get_or_init(|| {
            let kind = match (self.downloading, self.broken) {
                (None, false) if self.launcher.is_none() && self.leads_out.is_none() => SharedString::new_static(self.file_kind(Kind::display_name)),
                _ => self.kind_text().into(),
            };
            let name = display_basename(self.label().as_ref()).into();
            std::sync::Arc::new(ShownTexts { name, size: self.size_text().into(), modified: olo_sync::Mutex::new(None), kind })
        })
    }

    /// Keep the formatted date across repaints and resizes. Only a row
    /// that comes into view after a settings change needs new text.
    pub fn modified_text(&self) -> SharedString {
        let format = olo_kit_base::files::time_format();
        let mut saved = self.shown().modified.lock().unwrap();
        if let Some(date) = saved.as_ref()
            && date.format == format
        {
            return date.text.clone();
        }
        let text: SharedString = format_time(self.modified).into();
        *saved = Some(Modified { format, text: text.clone() });
        text
    }

    /// Downloads show the final name. Launchers keep their file name
    /// until the main command has permission to run. (Drawn on one line,
    /// as `shown().name`.)
    pub fn label(&self) -> &str {
        if let Some(l) = &self.launcher {
            return &l.label;
        }
        match self.downloading {
            Some(_) => download_name(&self.name).unwrap_or(&self.name),
            None => &self.name,
        }
    }

    /// How far along a download being written is (0–1), if it knows.
    pub fn progress(&self) -> Option<f32> {
        let total = self.downloading.flatten().filter(|&t| t > 0)?;
        Some((self.size as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    /// Its Size column: a download's "3.1 of 10 MB"; nothing for a
    /// broken link, which has nothing to measure.
    pub fn size_text(&self) -> String {
        match (self.is_dir || self.broken, self.downloading.flatten()) {
            (true, _) => "—".into(),
            (false, Some(total)) => olo_kit_base::files::format_progress(self.size, total),
            (false, None) => format_size(self.size),
        }
    }

    /// Its Size column's text in `room` points: a download's "3.1 of 10
    /// MB" where that fits, else what's done so far, "3.1 MB" (its Kind
    /// says how far along it is), not "3.1 of 1…"; else `shown`'s.
    pub fn size_text_within(&self, room: f32) -> SharedString {
        let size = &self.shown().size;
        let font = olo_kit::style::ui_font(olo_kit::FontWeight::NORMAL);
        if self.downloading.is_some() && f32::from(olo_kit::style::text_width(size.clone(), olo_kit::style::PLAIN_SIZE, font)) > room {
            return format_size(self.size).into();
        }
        size.clone()
    }

    /// A remote listing supplies only a name and metadata. Classify these
    /// names for the Kind column without changing the filename or giving
    /// a remote file a local launch action.
    pub(crate) fn file_kind(&self, ordinary: impl FnOnce(Kind) -> &'static str) -> &'static str {
        if !self.is_dir {
            let launcher = self.name.strip_suffix(".desktop").is_some_and(|stem| !stem.is_empty());
            if (launcher || download_name(&self.name).is_some()) && is_remote(&self.path) {
                return if launcher { olo_kit::tr!("Launcher") } else { olo_kit::words::tr_keyed("File Downloading", "Downloading") };
            }
        }
        ordinary(self.kind)
    }

    /// Its Kind column: "Downloading, 31%" for a download, "Broken Link"
    /// for a link whose target is gone, "Link to /etc" for one leading out
    /// of what the view may show.
    pub fn kind_text(&self) -> String {
        if let Some(to) = &self.leads_out {
            return olo_kit::tr!("Link to {}", to);
        }
        if self.broken {
            return olo_kit::tr!("Broken Link").into();
        }
        if let Some(l) = &self.launcher {
            let kind = if l.missing.is_some() { olo_kit::tr!("Broken Launcher") } else { olo_kit::tr!("Launcher") };
            return kind.into();
        }
        match (self.downloading, self.progress()) {
            (Some(_), Some(p)) => olo_kit::tr!("Downloading, {}", olo_kit::style::percent(f64::from((p * 100.0).floor()), 0)),
            (Some(_), None) => olo_kit::words::tr_keyed("File Downloading", "Downloading").into(),
            (None, _) => self.file_kind(Kind::display_name).into(),
        }
    }

    /// Whether views draw the item faded with the broken mark: a broken
    /// link, or a launcher whose program is gone.
    pub fn faded(&self) -> bool {
        self.broken || self.launcher.as_ref().is_some_and(|l| l.missing.is_some())
    }
}

/// Why a link can't be opened, as it is when it's opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkProblem {
    /// What it points to isn't there.
    Missing,
    /// What it points to is a link to something that isn't there.
    Chain,
    /// What it points to is where this person may not go.
    NoPermission,
    /// It points through links that lead round in a loop.
    Loop,
    /// Anything else (a disk that doesn't answer; logged).
    Unreachable,
    /// It isn't there itself any more (gone since it was listed).
    Gone,
}

/// A link that can't be opened: its label, the folder it is in, why,
/// and what it points to (`.` and `..` taken out), for an alert.
#[derive(Debug, Clone, PartialEq)]
pub struct Unopened {
    pub label: String,
    pub folder: Option<PathBuf>,
    pub problem: LinkProblem,
    pub target: Option<PathBuf>,
}

/// Why the link at `path` can't be opened, looked at now (not as it was
/// listed: what it points to may be back, or gone, since), with what it
/// points to; None where `path` isn't a link or what it points to is
/// there. It reads the disk: for a worker thread.
pub fn link_problem(path: &Path) -> Option<(LinkProblem, Option<PathBuf>)> {
    if !fs::symlink_metadata(path).ok()?.file_type().is_symlink() {
        return None;
    }
    let e = fs::metadata(path).err()?;
    let problem = match (e.kind(), e.raw_os_error()) {
        // (A file where the way to it has a folder: as good as missing.)
        (std::io::ErrorKind::NotFound, _) | (_, Some(libc::ENOTDIR)) => LinkProblem::Missing,
        (std::io::ErrorKind::PermissionDenied, _) => LinkProblem::NoPermission,
        (_, Some(libc::ELOOP)) => LinkProblem::Loop,
        _ => {
            tracing::info!("link {}: {e}", path.display());
            LinkProblem::Unreachable
        }
    };
    // What it points to as written, joined to its folder: that is what's
    // looked at (with its "." and ".." taken out, "missing/../notes.txt"
    // was taken for the "notes.txt" beside it, which may well be there:
    // review, 2026-11-28); and shown so where taking them out could change
    // what it names (`collapses_safely`).
    let raw = fs::read_link(path).ok().map(|t| path.parent().map_or_else(|| t.clone(), |p| p.join(&t)));
    // (Where what it points to is there and a link itself, it's that
    // link's that's missing.)
    let problem = match &raw {
        Some(t) if problem == LinkProblem::Missing && fs::symlink_metadata(t).is_ok_and(|m| m.file_type().is_symlink()) => LinkProblem::Chain,
        _ => problem,
    };
    let target = raw.map(|t| if collapses_safely(&t) { lexical(&t) } else { t });
    Some((problem, target))
}

/// Whether taking `path`'s ".." out as written names what it names: each
/// ".." is after a folder that's there and is a folder, not a link (one
/// that isn't there, or a link to another, makes ".." mean something else
/// on the disk). It reads the disk: for a worker thread.
fn collapses_safely(path: &Path) -> bool {
    use std::path::Component;
    let mut at = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                if !fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
                    return false;
                }
                at.pop();
            }
            Component::CurDir => {}
            c => at.push(c),
        }
    }
    true
}

/// `path` with its "." and ".." taken out as written, not following any
/// link on the way (a link to "../Documents/a.txt" points to the
/// Documents beside its folder, and says so by that name).
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // ("/.." is "/".)
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            c => out.push(c),
        }
    }
    out
}

/// `entries` parted, each local item and each Rex link looked at as it is now (not as it
/// was listed: a file since a link to nothing, a link since gone): those
/// that can be opened, read again, and those that can't, and why. It reads
/// the disk: for a worker thread.
pub fn reachable(entries: Vec<Entry>) -> (Vec<Entry>, Vec<Unopened>) {
    let permissions = LauncherRead::new();
    let (mut fine, mut unopened) = (Vec::new(), Vec::new());
    for e in entries {
        if e.is_link
            && let Some(rex) = RexPath::from_path(&e.path)
        {
            let status = crate::remote::stat(&rex);
            let mut problem = LinkProblem::Unreachable;
            let mut target = None;
            if let Ok(st) = status {
                if !st.exists {
                    problem = LinkProblem::Gone;
                } else if let Some(fresh) = st.entry
                    && !fresh.broken
                {
                    fine.push(fresh);
                    continue;
                } else if let Some(raw) = st.link_target {
                    // A relative target starts beside the link on the
                    // host. Keep any .. in it as the host wrote it.
                    let mut remote = RexPath::new(st.host, &st.resolved);
                    remote.path = if raw.starts_with('/') { raw } else { format!("{}/{}", remote.parent().map_or(String::new(), |p| p.path).trim_end_matches('/'), raw) };
                    target = Some(remote.to_path_buf());
                }
            }
            unopened.push(Unopened { label: display_path(&e.path), folder: None, problem, target });
            continue;
        }
        if is_remote(&e.path) {
            fine.push(e);
            continue;
        }
        let unopened_as = |problem, target| Unopened { label: e.label().to_owned(), folder: e.path.parent().map(Path::to_owned), problem, target };
        match link_problem(&e.path) {
            Some((problem, target)) => unopened.push(unopened_as(problem, target)),
            // (Gone itself: not the row it was, opened as if there.)
            None => match entry_checked(&e.path, Some(&permissions)).ok().flatten() {
                Some(fresh) => fine.push(fresh),
                None => unopened.push(unopened_as(LinkProblem::Gone, None)),
            },
        }
    }
    (fine, unopened)
}

/// What an alert says of links that can't be opened: which, in bold,
/// and why under it ("“a” can’t be opened." over "The item it points to
/// is missing: “b”.": both visual reviews, 2026-11-28), with what each
/// points to by name (and the folder that is in, where that isn't the
/// link's own); several together, once. None for none.
pub fn cannot_open_text(unopened: &[Unopened]) -> Option<String> {
    let (first, rest) = unopened.split_first()?;
    if rest.is_empty() {
        let name = first.target.as_ref().and_then(|t| t.file_name()).map(|n| n.to_string_lossy().into_owned());
        let folder = first.target.as_ref().and_then(|t| t.parent()).filter(|f| Some(*f) != first.folder.as_deref());
        let what = if let Some(remote) = first.target.as_ref().filter(|path| is_remote(path)) {
            Some(olo_kit::tr!("“{}”", remote.display()))
        } else {
            name.map(|name| match folder {
                Some(folder) => olo_kit::tr!("“{}” in {}", name, display_path(folder)),
                None => olo_kit::tr!("“{}”", name),
            })
        };
        let why = match (first.problem, what) {
            // (The name last: a long one, which can't be broken, takes the
            // next line whole, not "is missing." left alone on it: Gemini's
            // look, 2026-11-28.)
            (LinkProblem::Missing, Some(what)) => olo_kit::tr!("The item it points to is missing: {}.", what),
            (LinkProblem::Missing, None) => olo_kit::tr!("The item it points to is missing.").to_owned(),
            (LinkProblem::Chain, Some(what)) => olo_kit::tr!("The link it points to, {}, points to an item that’s missing.", what),
            (LinkProblem::Chain, None) => olo_kit::tr!("The link it points to points to an item that’s missing.").to_owned(),
            (LinkProblem::NoPermission, Some(what)) => olo_kit::tr!("You don’t have permission to open the item it points to, {}.", what),
            (LinkProblem::NoPermission, None) => olo_kit::tr!("You don’t have permission to open the item it points to.").to_owned(),
            (LinkProblem::Loop, _) => olo_kit::tr!("It points through links that lead round in a loop.").to_owned(),
            (LinkProblem::Unreachable, Some(what)) => olo_kit::tr!("The item it points to, {}, can’t be reached.", what),
            (LinkProblem::Unreachable, None) => olo_kit::tr!("The item it points to can’t be reached.").to_owned(),
            (LinkProblem::Gone, _) => olo_kit::tr!("It’s no longer there.").to_owned(),
        };
        return Some(format!("{}\n\n{why}", olo_kit::tr!("“{}” can’t be opened.", first.label)));
    }
    let which = match rest {
        [second] => olo_kit::tr!("“{}” and “{}” can’t be opened.", first.label, second.label),
        _ => olo_kit::tr!("“{}” and {} other links can’t be opened.", first.label, rest.len()),
    };
    let all = |p: LinkProblem| unopened.iter().all(|u| u.problem == p);
    let why = if unopened.iter().all(|u| matches!(u.problem, LinkProblem::Missing | LinkProblem::Chain)) {
        olo_kit::tr!("The items they point to are missing.")
    } else if all(LinkProblem::NoPermission) {
        olo_kit::tr!("You don’t have permission to open the items they point to.")
    } else {
        olo_kit::tr!("The items they point to are missing or can’t be reached.")
    };
    Some(format!("{which}\n\n{why}"))
}

pub use olo_kit_base::files::{Kind, format_size, format_time, kind_for};
pub use olo_kit_base::tracker::{ARMADA_SCHEME, REX_SCHEME, RemoteScheme, RexPath};

/// Whether `path` addresses a remote host: a Rex host's (`rex://HOST/PATH`),
/// or an Olo Agent Armada host's home (`armada://HOST/~/PATH`).
pub fn is_remote(path: &Path) -> bool {
    RexPath::is_remote_path(path)
}

/// Parse `path` as a `RexPath` (of either scheme), if it is one.
pub fn rex_path(path: &Path) -> Option<RexPath> {
    RexPath::from_remote_path(path)
}

/// Parent directory of a local or `rex://` path.
pub fn parent_of(path: &Path) -> Option<PathBuf> {
    if let Some(rex) = rex_path(path) {
        return rex.parent().map(|p| p.to_path_buf());
    }
    if is_remote(path) {
        return None;
    }
    path.parent().map(Path::to_owned)
}

/// Append a child segment to a local or `rex://` folder path.
pub fn join_name(dir: &Path, name: &str) -> PathBuf {
    if let Some(rex) = rex_path(dir) {
        return rex.join(name).to_path_buf();
    }
    dir.join(name)
}

/// Leaf name of a local or `rex://` path.
pub fn leaf_name(path: &Path) -> String {
    if let Some(rex) = rex_path(path) {
        return rex.file_name().to_owned();
    }
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into())
}

/// Only the host can tell where a parent step leads after following a
/// link. A path with such a step cannot supply a chain of child folders.
fn remote_suffix<'a>(path: &'a RexPath, ancestor: &RexPath) -> Option<&'a str> {
    if !path.same_host(ancestor) {
        return None;
    }
    if path.path == ancestor.path {
        return Some("");
    }
    let tail = if ancestor.path == "/" { path.path.strip_prefix('/')? } else { path.path.strip_prefix(&ancestor.path)?.strip_prefix('/')? };
    (!tail.split('/').any(|part| part == "..")).then_some(tail)
}

/// Whether `path` equals `ancestor` or lies beneath it.
pub fn starts_with_dir(path: &Path, ancestor: &Path) -> bool {
    match (rex_path(path), rex_path(ancestor)) {
        (Some(p), Some(a)) => remote_suffix(&p, &a).is_some(),
        (None, None) => path.starts_with(ancestor),
        _ => false,
    }
}

/// Child path segments from `ancestor` down to `path` (empty if equal, `None` if unrelated).
pub fn relative_segments(path: &Path, ancestor: &Path) -> Option<Vec<String>> {
    match (rex_path(path), rex_path(ancestor)) {
        (Some(p), Some(a)) => Some(remote_suffix(&p, &a)?.split('/').filter(|s| !s.is_empty()).map(str::to_owned).collect()),
        (None, None) => path.strip_prefix(ancestor).ok().map(|r| r.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect()),
        _ => None,
    }
}

/// Lossless child components from `ancestor` down to `path` (preserving non-UTF-8
/// Unix filenames locally while reusing `relative_segments` for `rex://` paths).
pub fn relative_components(path: &Path, ancestor: &Path) -> Option<Vec<std::ffi::OsString>> {
    if is_remote(path) || is_remote(ancestor) {
        return relative_segments(path, ancestor).map(|v| v.into_iter().map(std::ffi::OsString::from).collect());
    }
    path.strip_prefix(ancestor).ok().map(|r| r.components().map(|c| c.as_os_str().to_os_string()).collect())
}

/// Append a lossless `OsStr` child segment to a local or `rex://` folder path.
pub fn join_os(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    if let Some(rex) = rex_path(dir) {
        return rex.join(&name.to_string_lossy()).to_path_buf();
    }
    dir.join(name)
}

/// Read metadata without opening a launcher or resolving its program or icon.
pub fn entry(path: &Path) -> Option<Entry> {
    entry_checked(path, None).ok().flatten()
}

/// Read an item for display or launch on a worker.
pub fn entry_on_worker(path: &Path) -> Option<Entry> {
    worker_reader()(path)
}

/// Use one permission snapshot per listing, search or batch of changes.
pub fn worker_reader() -> impl Fn(&Path) -> Option<Entry> + Send + Sync {
    let permissions = LauncherRead::new();
    move |path| entry_checked(path, Some(&permissions)).ok().flatten()
}

struct LauncherRead {
    permissions: std::sync::OnceLock<olo_xdg::launcher::Permissions>,
    apps: u64,
}

impl LauncherRead {
    fn new() -> Self {
        Self { permissions: Default::default(), apps: olo_xdg::experimental::generation() }
    }
}

/// Fallible local/remote entry read used by strict listing verification so
/// metadata I/O and permission errors (e.g. a mode-`0444` directory whose names
/// can be enumerated without search permission) propagate instead of yielding
/// an apparently empty directory.
/// With `launchers`, a launcher's file is read (`launchers::read`): its
/// name and icon, and whether its program is there.
fn entry_checked(path: &Path, launchers: Option<&LauncherRead>) -> std::io::Result<Option<Entry>> {
    if let Some(rex) = rex_path(path) {
        return Ok(crate::remote::stat(&rex).ok().and_then(|s| s.entry));
    }
    if is_remote(path) {
        return Ok(None);
    }
    let lmeta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let is_link = lmeta.file_type().is_symlink();
    let ident = Some((lmeta.dev(), lmeta.ino()));
    let (seconds, nanos) = (lmeta.ctime(), lmeta.ctime_nsec() as u32);
    // A link is what it points to; one pointing to nothing is broken,
    // and has only its own (its size the length of the target's name).
    let (meta, broken) = match is_link.then(|| fs::metadata(path)) {
        Some(Ok(target)) => (target, false),
        Some(Err(_)) => (lmeta, true),
        None => (lmeta, false),
    };
    let is_dir = meta.is_dir();
    let mode = meta.permissions().mode();
    let downloading = (!is_dir).then(|| download_name(path.file_name()?.to_str()?)).flatten().map(|done| (path.with_file_name(done), olo_kit_base::files::expected_size(path)));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
    // (A launcher is read as it is listed, on the lister's worker: a file
    // of a few hundred bytes, and only one named `….desktop`.)
    let launcher = if is_dir || broken || downloading.is_some() { None } else { launchers.and_then(|read| crate::launchers::read(path, &read.permissions)) };
    let link = if is_link { fs::read_link(path).ok().map(std::sync::Arc::new) } else { None };
    let program = if is_link { link.as_deref().map(PathBuf::as_path) } else { Some(path) };
    let icon = if is_dir || broken { None } else { program.and_then(app_icon) };
    let kind = kind_for(downloading.as_ref().map_or(path, |(done, _)| done.as_path()), is_dir, mode);
    let thumbnail = if matches!(kind, Kind::Image | Kind::Video) || kind.is_project() { crate::thumbs::version(&meta) } else { 0 };
    Ok(Some(Entry {
        name,
        path: path.to_owned(),
        is_dir,
        is_link,
        broken,
        size: if is_dir || broken { 0 } else { meta.size() },
        modified: meta.modified().ok(),
        mode,
        // A download is the kind it will be.
        kind,
        app_icon: icon,
        launcher,
        downloading: downloading.map(|(_, total)| total),
        leads_out: None,
        ident,
        shown: Shown { created: meta.created().ok(), source: ListingSource::Local { link, apps: launchers.map_or(0, |read| read.apps), seconds, nanos }, thumbnail, ..Default::default() },
    }))
}

/// Discard old launcher labels immediately. When enabling, the worker
/// needs to check plain .desktop files too. A copy may have any name.
pub fn refresh_launchers<'a>(entries: impl IntoIterator<Item = &'a mut Entry>) -> bool {
    let apps = olo_xdg::experimental::generation();
    // The initial setting is off. Until the first switch, no listing can be stale.
    if apps == 0 {
        return false;
    }
    let mut changed = false;
    let mut paths = Vec::new();
    for e in entries {
        let ListingSource::Local { apps: listed, .. } = &mut e.shown.source else { continue };
        if *listed == apps || e.is_dir || e.broken || !e.name.ends_with(".desktop") || is_remote(&e.path) {
            continue;
        }
        *listed = apps;
        if let Some(l) = &e.launcher {
            if !l.entry.is_otalk() {
                continue;
            }
            e.launcher = None;
            e.shown.clear();
            changed = true;
        }
        if olo_xdg::experimental::otalk_enabled() {
            paths.push(e.path.clone());
        }
    }
    if !paths.is_empty() {
        crate::ask(crate::FolderAsk::Reread(paths));
    }
    changed
}

/// One of our applications' icons, for its program or a link to it.
fn app_icon(target: &Path) -> Option<&'static str> {
    let name = target.file_name()?.to_str()?;
    olo_xdg::apps::OUR_APPS.iter().find(|(bin, _, _)| *bin == name).map(|(_, _, icon)| *icon)
}

/// The app id of the running application program `e` is (or links to),
/// when it can open another window: New Window asks it for one.
pub fn running_app(e: &Entry) -> Option<String> {
    e.app_icon?;
    let target = if e.is_link { fs::read_link(&e.path).ok()? } else { e.path.clone() };
    let bin = target.file_name()?.to_str()?;
    if !olo_xdg::apps::NEW_WINDOW.contains(&bin) {
        return None;
    }
    let id = olo_xdg::apps::app_id_of(bin)?;
    olo_kit_base::instance::running(&id).then_some(id)
}

/// Apps whose windows aren't grouped, as app_server's settings last said
/// (kept by the settings watch, so menus never wait for app_server).
pub static UNGROUPED: olo_sync::Mutex<Vec<String>> = olo_sync::Mutex::new(Vec::new());

/// The app id of the application `e` is: one of our programs (or a link
/// to one), or a `.desktop` entry (its id, which Wayland apps use).
pub fn app_id(e: &Entry) -> Option<String> {
    if e.is_dir {
        return None;
    }
    if e.app_icon.is_some() {
        let target = if e.is_link { fs::read_link(&e.path).ok()? } else { e.path.clone() };
        return olo_xdg::apps::app_id_of(target.file_name()?.to_str()?);
    }
    let id = &e.active_launcher()?.entry.id;
    (!id.is_empty()).then(|| id.clone())
}

/// Group Windows for `e`'s app: shown when it is an application, checked
/// while its windows are grouped.
pub fn grouping_item(menu: olo_kit::Menu, e: Option<&Entry>) -> olo_kit::Menu {
    let Some(app) = e.and_then(app_id) else { return menu };
    let grouped = !UNGROUPED.lock().is_ok_and(|u| u.contains(&app));
    menu.item("Group Windows", "group-windows").checked(grouped)
}

/// Group or ungroup `e`'s app's windows (saved in app_server's settings).
pub fn toggle_grouping(e: Option<&Entry>) {
    if let Some(app) = e.and_then(app_id) {
        let grouped = !UNGROUPED.lock().is_ok_and(|u| u.contains(&app));
        olo_kit_base::settings::set_groups_windows(&app, !grouped);
    }
}

/// Ask the running app `app_id` for another window, off the UI thread.
pub fn new_window(app_id: String) {
    std::thread::spawn(move || olo_kit_base::instance::forward(&app_id, &["--new-window".to_owned()]));
}

pub fn list(dir: &Path, hidden: bool) -> std::io::Result<Vec<Entry>> {
    list_counting(dir, hidden, &std::sync::atomic::AtomicU64::new(0))
}

/// [`list`], counting items into `count` as it goes (for progress).
pub fn list_counting(dir: &Path, hidden: bool, count: &std::sync::atomic::AtomicU64) -> std::io::Result<Vec<Entry>> {
    if dir == Path::new(REX_SCHEME) {
        let mut hosts = crate::remote::hosts().map_err(std::io::Error::other)?;
        hosts.sort_by(|a, b| b.state.is_connected().cmp(&a.state.is_connected()).then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase())));
        let entries: Vec<Entry> = hosts
            .into_iter()
            .map(|h| Entry {
                path: RexPath::new(&h.authority, "/").to_path_buf(),
                name: if h.authority == h.label { h.label } else { format!("{} ({})", h.label, h.authority) },
                is_dir: true,
                is_link: false,
                broken: false,
                size: 0,
                modified: None,
                mode: 0o755,
                kind: Kind::Folder,
                app_icon: Some("network"),
                downloading: None,
                leads_out: None,
                ident: None,
                launcher: None,
                shown: Shown::default(),
            })
            .collect();
        count.fetch_add(entries.len() as u64, std::sync::atomic::Ordering::Relaxed);
        return Ok(entries);
    }
    if let Some(rex) = rex_path(dir) {
        let res = crate::remote::list(&rex, hidden).map_err(std::io::Error::other)?;
        count.fetch_add(res.entries.len() as u64, std::sync::atomic::Ordering::Relaxed);
        return Ok(res.entries);
    }
    list_local_entries(dir, hidden, count, None, false, true)
}

/// [`list`] of a local folder with no launcher's file read: each listed
/// as the file it is. For a list made on the UI thread (the desktop's),
/// whose launchers a worker reads after.
pub fn list_quick(dir: &Path, hidden: bool) -> std::io::Result<Vec<Entry>> {
    list_local_entries(dir, hidden, &std::sync::atomic::AtomicU64::new(0), None, false, false)
}

/// List a local directory with per-entry cancellation checks and strict I/O
/// error propagation (for inline address verification, where a partial read
/// must not replace the currently shown folder).
pub fn list_local_cancellable(dir: &Path, hidden: bool, count: &std::sync::atomic::AtomicU64, cancel: &std::sync::atomic::AtomicBool) -> std::io::Result<Vec<Entry>> {
    list_local_entries(dir, hidden, count, Some(cancel), true, true)
}

fn list_local_entries(
    dir: &Path,
    hidden: bool,
    count: &std::sync::atomic::AtomicU64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    strict_errors: bool,
    launchers: bool,
) -> std::io::Result<Vec<Entry>> {
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
    }
    let mut v = Vec::new();
    let permissions = launchers.then(LauncherRead::new);
    let mut rd = fs::read_dir(dir)?;
    loop {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
        }
        let Some(res) = rd.next() else { break };
        let e = match res {
            Ok(e) => e,
            Err(err) if strict_errors => return Err(err),
            Err(_) => continue,
        };
        let name = e.file_name();
        if !hidden && name.to_string_lossy().starts_with('.') {
            continue;
        }
        let en = match entry_checked(&e.path(), permissions.as_ref()) {
            Ok(en) => en,
            Err(err) if strict_errors => return Err(err),
            Err(_) => None,
        };
        if let Some(en) = en {
            v.push(en);
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    Ok(v)
}

pub fn home() -> PathBuf {
    // (Read once: it's asked for every row drawn, and the environment
    // is searched from its start each time.)
    static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())).clone()
}

/// A path for display, with the home folder shortened to `~`.
pub fn display_path(p: &Path) -> String {
    if let Some(rex) = rex_path(p) {
        return rex.to_uri();
    }
    match p.strip_prefix(home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Where a folder window says it is, in its path field: [`display_path`],
/// but the Trash by its name, as its tab and the desktop call it, and a
/// folder in it under that name. (The field said
/// "~/.local/share/Trash/files", a folder nobody chose or knows: QA 001.)
pub fn shown_place(p: &Path) -> String {
    match p.strip_prefix(trash_files()) {
        Ok(rest) if rest.as_os_str().is_empty() => olo_kit::words::tr("Trash").to_owned(),
        Ok(rest) => format!("{}/{}", olo_kit::words::tr("Trash"), rest.display()),
        Err(_) => display_path(p),
    }
}

/// Where an item in the Trash came from, and when it was put there (its
/// record's own time: written as it went). None where it has no record.
/// Reads the disk: call it on a worker.
pub fn trashed_from(item: &Path) -> Option<(PathBuf, Option<std::time::SystemTime>)> {
    let (origin, record) = trash_origin(item).ok()?;
    Some((origin, fs::metadata(record).and_then(|m| m.modified()).ok()))
}

/// A display name for a folder: "Home" for $HOME, the volume name for "/",
/// or `"folder — host"` for a remote Rex host folder.
pub fn display_name(path: &Path) -> String {
    if let Some(rex) = rex_path(path) {
        return rex.window_title();
    }
    if path == home() {
        return "Home".into();
    }
    if path == Path::new("/") {
        return volume_label();
    }
    if path == trash_files() {
        return olo_kit::words::tr("Trash").to_owned();
    }
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

fn demo_volume() -> Option<String> {
    std::env::var("OLO_TRACKER_DEMO_VOLUME").ok().filter(|n| !n.trim().is_empty())
}

// readme-shots gives its Agent Screen both a disk name and a person's Deskbar.
// Setting the name alone still leaves every other disk visible.
fn picture_disks() -> bool {
    olo_xdg::screen().is_some() && std::env::var_os("OLO_DESKBAR_DEMO_PERSON").is_some_and(|v| v == "1") && demo_volume().is_some()
}

/// The boot volume's name, as BeOS showed it on the desktop: the
/// computer's. (`OLO_TRACKER_DEMO_VOLUME=NAME` gives it another, for
/// pictures taken on a computer whose own name isn't theirs to show:
/// tools/dev/readme-shots on a dev server.)
pub fn volume_label() -> String {
    if let Some(name) = demo_volume() {
        return name.trim().to_owned();
    }
    fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty() && s != "localhost").unwrap_or_else(|| "System".into())
}

// ---- operations ---------------------------------------------------------

pub use olo_files::file::{NotYours, OwnFolder, rename_new, rename_new_from};
pub use olo_files::trash::{Moved, claim, move_into_free, move_to_trash_in, trash_dir, trash_files, trash_is_empty, trash_name, trash_origin, unique, write_new};

pub use olo_files::names::{copy_name, copy_target};

/// Metadata travels with each local item only until the holder records Undo.
/// A remote creation or an unavailable identity has no local metadata.
pub type Created = (PathBuf, Option<fs::Metadata>);

pub fn new_folder(dir: &Path) -> std::io::Result<PathBuf> {
    new_folder_recorded(dir).map(|(path, _)| path)
}

pub fn new_folder_recorded(dir: &Path) -> std::io::Result<Created> {
    if let Some(rex) = rex_path(dir) {
        let (made, _) = crate::remote::mkdir(&rex.join("New Folder"), true).map_err(std::io::Error::other)?;
        return Ok((made.to_path_buf(), None));
    }
    let p = unique(dir, "New Folder");
    fs::create_dir(&p)?;
    let metadata = fs::symlink_metadata(&p).ok().filter(fs::Metadata::is_dir);
    Ok((p, metadata))
}

pub use olo_files::file::{PendingRename, RenameAttempt};

/// Tracker's local Edit Name. A remote rename needs the host's own checks.
pub fn try_rename_item(from: &Path, to: &Path, expected: (u64, u64)) -> std::io::Result<RenameAttempt> {
    local_rename(from, to, expected, None)
}

/// Undo has already verified this source and keeps it open across the call.
pub fn try_rename_open_item(from: &Path, to: &Path, held: &fs::File, parent: Option<&fs::File>) -> std::io::Result<RenameAttempt> {
    let item = held.metadata()?;
    local_rename(from, to, (item.dev(), item.ino()), parent)
}

fn local_rename(from: &Path, to: &Path, expected: (u64, u64), parent: Option<&fs::File>) -> std::io::Result<RenameAttempt> {
    if is_remote(from) || is_remote(to) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    olo_files::file::try_rename_item(from, to, expected, parent)
}

pub fn rename_error(e: std::io::Error) -> std::io::Error {
    if e.kind() == std::io::ErrorKind::AlreadyExists { std::io::Error::other("a file with that name already exists") } else { e }
}

pub fn rename(path: &Path, name: &str) -> std::io::Result<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return Err(std::io::Error::other("invalid name"));
    }
    if let Some(rex) = rex_path(path) {
        let parent = rex.parent().ok_or_else(|| std::io::Error::other("cannot rename root"))?;
        let to = parent.join(name);
        let moved = crate::remote::rename(&rex, &to, false).map_err(std::io::Error::other)?;
        return Ok(moved.to_path_buf());
    }
    let to = path.with_file_name(name);
    if to == path {
        return Ok(to);
    }
    // (Never over what has that name: not one that was looked for and
    // not seen (a link to nothing), nor one made since the look. BUG-16.)
    olo_files::file::rename_item(path, &to).map(|()| to).map_err(rename_error)
}

/// The link itself is the item to undo, including a link to a missing file.
pub(crate) fn recorded_link(path: PathBuf) -> Created {
    let metadata = fs::symlink_metadata(&path).ok().filter(|m| m.file_type().is_symlink());
    (path, metadata)
}

pub fn make_link(path: &Path) -> std::io::Result<PathBuf> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    let name = format!("{} link", path.file_name().unwrap_or_default().to_string_lossy());
    let to = unique(dir, &name);
    std::os::unix::fs::symlink(path, &to)?;
    Ok(to)
}

/// A link to `path` in `dir` ("name link" if `dir` is where it is).
pub fn link_into(path: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let to = if path.parent() == Some(dir) { unique(dir, format!("{name} link")) } else { unique(dir, &name) };
    std::os::unix::fs::symlink(path, &to)?;
    Ok(to)
}

/// A link to the program `path` in `dir`, named as the application is when
/// it is one of ours ("Terminal", not "olo-terminal").
pub fn app_link_into(path: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let name = olo_xdg::apps::OUR_APPS.iter().find(|(bin, _, _)| *bin == file).map_or(file.as_str(), |(_, name, _)| *name);
    let to = unique(dir, name);
    std::os::unix::fs::symlink(path, &to)?;
    Ok(to)
}

/// Text dropped on a folder, saved there as a clipping file named after
/// its first words (BeOS's Tracker made the same).
pub fn clipping(dir: &Path, text: &str) -> std::io::Result<PathBuf> {
    clipping_recorded(dir, text).map(|(path, _)| path)
}

pub(crate) fn clipping_recorded(dir: &Path, text: &str) -> std::io::Result<Created> {
    let first: String = text.split_whitespace().take(6).collect::<Vec<_>>().join(" ");
    let mut name: String = first.chars().filter(|c| *c != '/' && !c.is_control()).take(40).collect();
    name = name.trim_matches(['.', ' ']).to_owned();
    if name.is_empty() {
        name = "Clipping".into();
    }
    let file_name = format!("{name} clipping.txt");
    save_new_recorded(dir, &file_name, text.as_bytes())
}

/// A file dropped by its contents (`name`, `data`) into `dir`: under its
/// name, or a free one beside it.
pub fn save_new(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    save_new_recorded(dir, name, data).map(|(path, _)| path)
}

pub(crate) fn save_new_recorded(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<Created> {
    if let Some(rex) = rex_path(dir) {
        let made = crate::remote::write_file(&rex.join(name), true, data).map_err(std::io::Error::other)?;
        return Ok((made.to_path_buf(), None));
    }
    olo_files::trash::write_new_recorded(dir, name, data).map(|(path, metadata)| (path, Some(metadata)))
}

/// A link dropped on a folder: a clipping holding its address, named by
/// its text (or its site).
pub fn link_clipping(dir: &Path, url: &str, title: &str) -> std::io::Result<PathBuf> {
    link_clipping_recorded(dir, url, title).map(|(path, _)| path)
}

pub(crate) fn link_clipping_recorded(dir: &Path, url: &str, title: &str) -> std::io::Result<Created> {
    let site = url.split_once("://").map_or(url, |(_, r)| r).split(['/', '?', '#']).next().unwrap_or("").trim_start_matches("www.");
    let words = if title.trim().is_empty() || title.trim() == url { site } else { title };
    let mut name: String = words.chars().filter(|c| *c != '/' && !c.is_control()).take(40).collect();
    name = name.trim_matches(['.', ' ']).to_owned();
    if name.is_empty() {
        name = "Link".into();
    }
    let file_name = olo_kit::tr!("{} link clipping.txt", name);
    let body = format!("{url}\n");
    save_new_recorded(dir, &file_name, body.as_bytes())
}

/// A picture pasted into a folder (`image/KIND` data from the
/// clipboard), saved there as "Pasted Picture" of its kind.
pub fn pasted_picture(dir: &Path, kind: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    pasted_picture_recorded(dir, kind, data).map(|(path, _)| path)
}

pub(crate) fn pasted_picture_recorded(dir: &Path, kind: &str, data: &[u8]) -> std::io::Result<Created> {
    let ext = match kind.trim_start_matches("x-") {
        "jpeg" | "jpg" | "pjpeg" => "jpg",
        "svg+xml" => "svg",
        "vnd.microsoft.icon" | "icon" => "ico",
        other => other,
    };
    let ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    let file_name = olo_kit::tr!("Pasted Picture.{}", if ext.is_empty() { "img" } else { &ext });
    save_new_recorded(dir, &file_name, data)
}

/// The name of the application `open` would use, when it is one of ours
/// (none for a broken link, which nothing opens).
pub fn opener_name(entry: &Entry) -> Option<String> {
    // (Nothing opens a launcher with another program: opening it starts
    // its application.)
    if entry.broken || entry.active_launcher().is_some() {
        return None;
    }
    let fmt = entry.mode & 0o170000;
    if fmt != 0 && fmt != 0o100000 && !entry.is_dir {
        return None;
    }
    match entry.kind {
        Kind::Folder => Some("Tracker".into()),
        Kind::Executable | Kind::Application => None,
        _ if is_remote(&entry.path) => {
            let mime = mime::from_name(&entry.name)?;
            opener::handler_cached(&mime).map(|h| h.name())
        }
        _ => opener::handler_cached(&mime::for_path(&entry.path)).map(|h| h.name()),
    }
}

/// Show any file in its own Viewer window.
/// A new Terminal tab in `dir` (in the Terminal window last in front;
/// a window if there is none).
pub fn open_in_terminal(dir: &Path) {
    let terminal = olo_xdg::find_program("olo-terminal").map_or_else(|| "olo-terminal".into(), PathBuf::into_os_string);
    if let Err(e) = opener::spawn(&[terminal, "--tab".into(), "-w".into(), dir.as_os_str().to_owned()]) {
        tracing::warn!("terminal in {}: {e}", dir.display());
    }
}

/// What Tracker answers for a folder on a host while no Rex client runs.
/// A folder window that has it as its error offers to open one.
pub fn rex_stopped() -> &'static str {
    olo_kit::tr!("Olo Rex Client isn’t running. Open it to browse files on remote hosts.")
}

/// How long a host can be connecting before the folder windows look again.
/// It can wait there for a password.
const CONNECTING_FOR: Duration = Duration::from_secs(600);

/// How the client stands to the host of `dir`, or to the list of hosts.
fn client_state(dir: &Path) -> HostState {
    match rex_path(dir) {
        Some(at) => crate::remote::host_state(&at),
        None if crate::remote::hosts().is_ok() => HostState::Connected,
        None => HostState::RexNotRunning,
    }
}

/// What the worker that follows the client is told.
enum News {
    /// A window can't show this folder, because its host stands so.
    Waits((PathBuf, HostState)),
    /// A client starts, answers now, or has ended.
    Client,
    /// One of its hosts can stand otherwise.
    Hosts,
}

/// Has the folder windows read again once the host of `dir` stands
/// otherwise than it `was`. Each one that still can't show its folder then
/// comes here again. One worker follows every host, over one connection,
/// because the client answers only a few programs at once. A host can stay
/// disconnected for days, so the worker sleeps until it is told something.
pub(crate) fn follow_client(dir: PathBuf, was: HostState) {
    static WORKER: std::sync::OnceLock<mpsc::Sender<News>> = std::sync::OnceLock::new();
    if !crate::remote::has_rex() {
        return;
    }
    let worker = WORKER.get_or_init(|| {
        let (tell, told) = mpsc::channel();
        let own = tell.clone();
        std::thread::spawn(move || hear_client(&own, &told));
        tell
    });
    let _ = worker.send(News::Waits((dir, was)));
}

fn hear_client(tell: &mpsc::Sender<News>, told: &mpsc::Receiver<News>) {
    use olo_rex_manage::{Ask, Client, Page, Tell, serving, socket_path};
    let role = serving::role_file().unwrap_or_else(|_| socket_path());
    let came = tell.clone();
    let watch = olo_kit::watch::watch([role.clone()], move |_| drop(came.send(News::Client)));
    let (mut waiting, mut client) = (Vec::<(PathBuf, HostState)>::new(), None);
    // The windows read again once at most for each thing the client says.
    let mut said = true;
    loop {
        let connecting = waiting.iter().any(|(_, was)| was.is_connecting());
        let news = if connecting { told.recv_timeout(CONNECTING_FOR) } else { told.recv().map_err(Into::into) };
        let late = news.is_err();
        match news {
            Ok(News::Waits(waits)) if waiting.contains(&waits) => continue,
            Ok(News::Waits(waits)) => waiting.push(waits),
            Ok(News::Client) => (client, said) = (None, true),
            Ok(News::Hosts) => said = true,
            Err(_) => {}
        }
        // (While the socket isn't there, every change in its folder wakes the
        // watch. So it is waited for only once a client has started.)
        if let Some(watch) = &watch {
            watch.set(std::iter::once(role.clone()).chain(serving::current().map(|_| socket_path())));
        }
        if late || said && waiting.iter().any(|(dir, was)| client_state(dir) != *was) {
            waiting.clear();
            said = false;
            crate::ask(crate::FolderAsk::ReloadAll);
        } else if waiting.is_empty() {
            client = None;
        } else if client.is_none() {
            let tell = tell.clone();
            let heard = move |said: Tell| {
                if let Tell::Hosts(_) = said {
                    let _ = tell.send(News::Hosts);
                }
            };
            client = Client::connect_at(&socket_path(), heard, || {});
            if let Some(client) = &client {
                client.say(&Ask::Show(vec![Page::Hosts]));
            }
        }
    }
}

/// Each of `dirs` in a new session of Olo Rex Client, whichever client
/// the person uses. For a folder on a host, the client shows that host.
pub fn open_in_rex(dirs: impl IntoIterator<Item = PathBuf>) {
    use olo_rex_manage::open::{Request, open as open_in_client};
    let mut requests: Vec<_> = dirs
        .into_iter()
        .map(|dir| match rex_path(&dir) {
            Some(at) => Request::Host { host: at.host },
            // (The list of hosts.)
            None if is_remote(&dir) => Request::Client,
            None => Request::Folder(dir),
        })
        .collect();
    requests.dedup();
    // One after another, on a worker: the first may have to start the client.
    std::thread::spawn(move || {
        let mut failed = None;
        for request in &requests {
            failed = open_in_client(request).err().or(failed);
        }
        if let Some(why) = failed {
            tracing::warn!("Olo Rex Client: {why}");
            crate::ask(crate::FolderAsk::Said(olo_kit::words::tr(why.message()).to_owned()));
        }
    });
}

pub fn open_in_viewer(path: &Path) {
    if let Some(rp) = rex_path(path) {
        std::thread::spawn(move || match crate::remote::read_to_cache(&rp) {
            Ok(local) => {
                let viewer = olo_xdg::find_program("olo-viewer").map_or_else(|| "olo-viewer".into(), PathBuf::into_os_string);
                if let Err(e) = opener::spawn(&[viewer, local.into_os_string()]) {
                    tracing::warn!("viewer {}: {e}", rp.to_uri());
                }
            }
            Err(e) => crate::ask(crate::FolderAsk::Said(olo_kit::tr!("Couldn’t open “{}”: {}", rp.file_name(), e))),
        });
        return;
    }
    let viewer = olo_xdg::find_program("olo-viewer").map_or_else(|| "olo-viewer".into(), PathBuf::into_os_string);
    if let Err(e) = opener::spawn(&[viewer, path.as_os_str().to_owned()]) {
        tracing::warn!("viewer {}: {e}", path.display());
    }
}

/// Open a file with the right application: ours where we have one,
/// otherwise the user's default (see `olo_xdg::open`). Programs run. A
/// link that can't be opened says why instead (`open_files`).
pub fn open(entry: &Entry) {
    open_files(std::slice::from_ref(entry), None);
}

/// Opens files, each as `open` does, the links among them looked at
/// first as they are now, on a worker thread (`reachable`: reading a
/// link waits on its disk, and what it points to may have come back, or
/// gone, since it was listed): those that can't be opened are said in
/// one alert however many there are (a selection of broken links was a
/// stack of alerts: review, 2026-11-28), and the rest opened.
pub fn open_files(entries: &[Entry], from: Option<OpenedFrom>) {
    open_checked(entries, from, false);
}

pub(crate) fn open_checked(entries: &[Entry], from: Option<OpenedFrom>, new_window: bool) {
    let (check, remote): (Vec<&Entry>, Vec<&Entry>) = entries.iter().partition(|e| !is_remote(&e.path) || e.is_link && RexPath::is_rex(&e.path));
    // (A link to a folder on a host is listed as the folder it leads to: gone into as one,
    // not read as a file there.)
    let folders = from.as_ref().map_or(0, |f| f.folders) + remote.iter().filter(|e| e.is_dir).count();
    let here = !new_window && folders + check.iter().filter(|e| e.is_dir).count() == 1;
    for e in remote {
        open_one(e, from.as_ref(), here);
    }
    if check.is_empty() {
        return;
    }
    let check: Vec<Entry> = check.into_iter().cloned().collect();
    std::thread::spawn(move || {
        let (fine, unopened) = reachable(check);
        // A folder now (a link to one that wasn't there when it was
        // listed): as a folder of the selection goes, in the window it
        // was opened from where it's the only one, else a window of its
        // own (it opened a window even for a lone folder in an existing
        // one: review, 2026-11-28).
        let here = !new_window && folders + fine.iter().filter(|e| e.is_dir).count() == 1;
        for e in &fine {
            open_one(e, from.as_ref(), here);
        }
        if let Some(why) = cannot_open_text(&unopened) {
            cannot_open(why);
        }
    });
}

/// A lone folder can open in the window it came from.
fn open_one(e: &Entry, from: Option<&OpenedFrom>, here: bool) {
    match (from, e.is_dir) {
        (_, false) => open_now(e),
        (Some(f), true) if here => crate::ask(crate::FolderAsk::GoIn { win: f.win, path: e.path.clone(), select: None }),
        (Some(f), true) => crate::holder().open_from(f.win, e.path.clone(), Some(f.path.clone())),
        (None, true) => crate::ask(crate::FolderAsk::Open { path: e.path.clone(), from: None }),
    }
}

/// The folder window a selection was opened in (`open_files`): its id
/// and folder, and how many folders of the selection it opened itself
/// (as they were listed).
#[derive(Clone, Debug)]
pub struct OpenedFrom {
    pub win: u64,
    pub path: PathBuf,
    pub folders: usize,
}

/// Shows `entry` in Viewer, looked at as it is now, on a worker (a link
/// to nothing since it was listed is said so, not handed to Viewer).
pub fn open_in_viewer_checked(entry: &Entry) {
    let entry = entry.clone();
    std::thread::spawn(move || {
        let (fine, unopened) = reachable(vec![entry]);
        if let Some(why) = cannot_open_text(&unopened) {
            return cannot_open(why);
        }
        if let Some(e) = fine.first() {
            open_in_viewer(&e.path);
        }
    });
}

/// Opens `entry`, a file, as it is (`open`).
fn open_now(entry: &Entry) {
    if let Some(rp) = rex_path(&entry.path) {
        let name = entry.name.clone();
        std::thread::spawn(move || match crate::remote::read_to_cache(&rp) {
            Ok(local) => {
                if let Err(e) = olo_protocol::launch::open(&opener::Target::Path(local)) {
                    crate::ask(crate::FolderAsk::Said(olo_kit::tr!("Couldn’t open “{}”: {}", name, e)));
                }
            }
            Err(e) => crate::ask(crate::FolderAsk::Said(olo_kit::tr!("Couldn’t open “{}”: {}", name, e))),
        });
        return;
    }
    // A launcher starts its application, asking first when Olo can't
    // vouch for what it runs. That reads files, so it runs off the UI
    // thread.
    if entry.launcher.is_some() {
        let e = entry.clone();
        std::thread::spawn(move || crate::launchers::open(&e, None));
        return;
    }
    // An archive Olo reads is looked into in Tracker, as a folder is.
    if !entry.is_dir && entry.kind == Kind::Archive && opens_inside(&entry.name) {
        crate::ask(crate::FolderAsk::OpenArchive(entry.path.clone()));
        return;
    }
    let (path, program) = (entry.path.clone(), matches!(entry.kind, Kind::Executable | Kind::Application));
    // Finding the handler reads files: not on the UI thread.
    std::thread::spawn(move || {
        let r = if program { opener::spawn(&[path.clone().into_os_string()]) } else { olo_protocol::launch::open(&opener::Target::Path(path.clone())) };
        if let Err(e) = r {
            tracing::warn!("open {}: {e}", path.display());
        }
    });
}

/// Says why something can't be opened, in a BeOS warning alert (from any
/// thread: an alert of the program's own).
pub fn cannot_open(why: String) {
    let _ = olo_kit::widgets::open_app_alert("Tracker", "warning", &why, &["OK"], |_| {});
}

/// Whether an archive by this name is one Tracker looks into (not a
/// package: an .rpm or .deb opens as it always has).
fn opens_inside(name: &str) -> bool {
    let n = name.to_lowercase();
    !(n.ends_with(".rpm") || n.ends_with(".deb"))
}

/// Recursive size of a folder and the number of items (files and folders)
/// inside it, for Get Info; capped by `limit` entries.
pub fn dir_size(path: &Path, limit: &mut u32) -> (u64, u64) {
    let (mut bytes, mut files) = (0, 0);
    if let Ok(rd) = fs::read_dir(path) {
        for e in rd.flatten() {
            if *limit == 0 {
                break;
            }
            *limit -= 1;
            if let Ok(m) = e.metadata() {
                if m.is_dir() {
                    let (b, f) = dir_size(&e.path(), limit);
                    bytes += b;
                    files += f + 1; // the folder is an item too
                } else {
                    bytes += m.len();
                    files += 1;
                }
            }
        }
    }
    (bytes, files)
}

/// Mounted volumes worth showing on the desktop: the root and anything
/// under /run/media or /media.
pub fn volumes() -> Vec<(String, PathBuf, &'static str)> {
    desktop_volumes(Path::new("/proc/mounts"))
}

fn desktop_volumes(table: &Path) -> Vec<(String, PathBuf, &'static str)> {
    let mut v = vec![(volume_label(), PathBuf::from("/"), "disk")];
    if picture_disks() {
        return v;
    }
    if let Ok(m) = fs::read_to_string(table) {
        for line in m.lines() {
            let mut f = line.split_whitespace();
            let (_dev, mnt) = (f.next().unwrap_or(""), f.next().unwrap_or(""));
            let mnt = mnt.replace("\\040", " ");
            if mnt.starts_with("/run/media/") || mnt.starts_with("/media/") {
                let p = PathBuf::from(&mnt);
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(mnt.clone());
                v.push((name, p, "usb"));
            }
        }
    }
    v
}

/// What the folder's status line shows. A download still checks the
/// destination with [`fs_space`], even on the sample desktop.
pub(crate) fn folder_free_bytes(path: &Path) -> Option<u64> {
    if picture_disks() && !is_remote(path) {
        return Some(142 << 30);
    }
    fs_space(path).map(|(free, _)| free)
}

/// Free / total bytes of the file system holding `path`.
pub fn fs_space(path: &Path) -> Option<(u64, u64)> {
    if is_remote(path) {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs fills the zeroed struct we own.
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        Some((st.f_bavail as u64 * st.f_frsize as u64, st.f_blocks as u64 * st.f_frsize as u64))
    }
}

pub fn permissions_string(mode: u32, is_dir: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_dir { 'd' } else { '-' });
    for shift in [6, 3, 0] {
        let m = (mode >> shift) & 7;
        s.push(if m & 4 != 0 { 'r' } else { '-' });
        s.push(if m & 2 != 0 { 'w' } else { '-' });
        s.push(if m & 1 != 0 { 'x' } else { '-' });
    }
    s
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn only_the_system_trash_gets_a_translated_folder_title() {
        let dir = crate::test_dir::new("tracker-trash-title-");
        let root = dir.path().to_str().unwrap();
        crate::test_language::in_locale("de", "UTC", &[("HOME", root), ("XDG_DATA_HOME", root)], || {
            assert_eq!(display_name(&trash_files()), "Papierkorb");
            assert_eq!(display_name(&home().join("Projects/Trash")), "Trash");
            assert_eq!(display_name(&trash_files().join("Trash")), "Trash");
        });
    }

    fn picture_home(screen: bool, person: bool) -> Option<String> {
        let mut scratch = None;
        olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("tracker-picture-")).path();
            child.env_clear().current_dir(home).env("HOME", home).env("XDG_RUNTIME_DIR", home).env("OLO_LANGUAGE", "en").env("OLO_TRACKER_DEMO_VOLUME", "Sample");
            if screen {
                child.env("OLO_SCREEN", "readme");
            }
            if person {
                child.env("OLO_DESKBAR_DEMO_PERSON", "1");
            }
        })
    }

    #[test]
    fn picture_volume_hides_extra_disks_after_mount_changes() {
        if picture_home(true, true).is_some() {
            return;
        }
        let table = home().join("mounts");
        fs::write(&table, "disk /media/Archive ext4 rw 0 0\n").unwrap();
        let expected = [("Sample".to_owned(), PathBuf::from("/"), "disk")];
        assert_eq!(desktop_volumes(&table), expected);
        fs::write(&table, "disk /run/media/sam/Photos ext4 rw 0 0\n").unwrap();
        assert_eq!(desktop_volumes(&table), expected);
    }

    #[test]
    fn picture_volume_label_alone_keeps_the_other_disks() {
        check_extra_disks(false, false);
    }

    #[test]
    fn picture_volume_label_on_an_ordinary_agent_screen_keeps_the_other_disks() {
        check_extra_disks(true, false);
    }

    fn check_extra_disks(screen: bool, person: bool) {
        if picture_home(screen, person).is_some() {
            return;
        }
        let table = home().join("mounts");
        fs::write(&table, "disk /media/Archive ext4 rw 0 0\ndisk /run/media/sam/Photos ext4 rw 0 0\n").unwrap();
        let labels: Vec<_> = desktop_volumes(&table).into_iter().map(|(name, _, _)| name).collect();
        assert_eq!(labels, ["Sample", "Archive", "Photos"]);
    }

    #[test]
    fn picture_volume_free_space_appears_in_the_folder_only() {
        use crate::{ViewMode, folder::FolderWin};
        use olo_kit::lint;

        if picture_home(true, true).is_some() {
            return;
        }
        let _lint = lint::Lint::new();
        let dir = home().join("Pictures");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("Notes"), "A photo").unwrap();
        assert_eq!(fs_space(&dir.join("missing")), None);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Pictures", 560., 360.), move |cx| FolderWin::new(1, dir, ViewMode::List, false, cx));
        lint::until_drawn(&window, "the folder's free space", |view, _| !view.loading && view.free_bytes.is_some());
        let nodes = lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("142 GB free")));
    }

    /// Rename never takes a name that is there, whatever is there: a link
    /// to nothing has the name too (looked for, it "wasn't there", and the
    /// rename went over it), and a file keeps its own. (BUG-16.)
    #[test]
    fn rename_never_takes_a_name_that_is_there() {
        let scratch = crate::test_dir::new("rename-");
        let dir = scratch.path();
        let (notes, link, other) = (dir.join("notes.txt"), dir.join("draft.txt"), dir.join("other.txt"));
        fs::write(&notes, "mine").unwrap();
        fs::write(&other, "another").unwrap();
        std::os::unix::fs::symlink(dir.join("nowhere"), &link).unwrap();
        for taken in ["draft.txt", "other.txt"] {
            assert!(rename(&notes, taken).is_err(), "{taken} is taken");
        }
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is still there");
        assert_eq!((fs::read_to_string(&notes).unwrap(), fs::read_to_string(&other).unwrap()), ("mine".to_owned(), "another".to_owned()));
        assert_eq!(rename(&notes, "final.txt").unwrap(), dir.join("final.txt"));
        assert_eq!(fs::read_to_string(dir.join("final.txt")).unwrap(), "mine");
    }

    #[test]
    fn edit_name_keeps_the_selected_entry_when_its_name_is_reused() {
        let scratch = crate::test_dir::new("rename-listed-");
        let dir = scratch.path();
        let (old, saved, new) = (dir.join("draft"), dir.join("saved"), dir.join("finished"));
        fs::write(&old, "mine").unwrap();
        let expected = entry(&old).unwrap().ident.unwrap();
        let held = fs::File::open(&old).unwrap();
        fs::rename(&old, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &old).unwrap();
        assert!(try_rename_item(&old, &new, expected).is_err());
        assert!(try_rename_open_item(&old, &new, &held, None).is_err());
        assert_eq!(fs::read_link(&old).unwrap(), saved);
        assert!(!new.exists());
        // A fresh edit of the link names the link itself.
        let link = entry(&old).unwrap().ident.unwrap();
        assert!(matches!(try_rename_item(&old, &new, link).unwrap(), RenameAttempt::Renamed));
        assert_eq!(fs::read_link(&new).unwrap(), saved);
        assert_eq!(fs::read(&saved).unwrap(), b"mine");
    }

    #[test]
    fn a_lists_texts_are_made_once_and_kept() {
        let e = Entry {
            path: PathBuf::from("/f/notes.txt"),
            name: "notes.txt".into(),
            is_dir: false,
            is_link: false,
            broken: false,
            size: 2048,
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            mode: 0o644,
            kind: Kind::Text,
            app_icon: None,
            downloading: None,
            leads_out: None,
            ident: None,
            launcher: None,
            shown: Shown::default(),
        };
        let fresh = e.clone();
        let s = e.shown();
        assert_eq!((s.name.as_str(), s.size.as_str(), s.kind.as_str()), ("notes.txt", "2.0 KB", "Text"));
        assert_eq!(e.modified_text().as_str(), format_time(e.modified));
        // Made once: asked again, the same texts.
        assert!(std::ptr::eq(e.shown(), s));
        // An entry whose texts were made is the entry it was.
        assert_eq!(e, fresh);
        // A copy keeps them.
        assert_eq!(e.clone().shown().size.as_str(), "2.0 KB");
    }

    #[test]
    fn downloads_show_as_they_will_be() {
        let scratch = crate::test_dir::new("dl-");
        let dir = scratch.path();
        let p = dir.join("Report.pdf.crdownload");
        std::fs::write(&p, vec![0u8; 3 * 1024 * 1024 + 100_000]).unwrap();
        let e = entry(&p).unwrap();
        assert_eq!((e.label(), e.kind, e.downloading), ("Report.pdf", Kind::Pdf, Some(None)));
        assert_eq!(e.kind_text(), "Downloading");
        if olo_kit_base::files::set_expected_size(&p, 10 * 1024 * 1024).is_some() {
            let e = entry(&p).unwrap();
            assert_eq!(e.kind_text(), "Downloading, 30%");
            assert_eq!(e.size_text(), "3.1 of 10 MB");
        }
        let uuid = "97559cc6-3e24-4649-9af3-dd7c9d7ee72d";
        let p = dir.join(format!("May.2026.pdf.3.{uuid}.download"));
        std::fs::write(&p, b"data").unwrap();
        let e = entry(&p).unwrap();
        assert_eq!((e.label(), e.kind, e.downloading), ("May.2026.pdf", Kind::Pdf, Some(None)));
        assert_eq!(e.progress(), None);
        if olo_kit_base::files::set_expected_size(&p, 16).is_some() {
            let e = entry(&p).unwrap();
            assert_eq!(e.downloading, Some(Some(16)));
            assert_eq!(e.progress(), Some(0.25));
            assert_eq!(e.kind_text(), "Downloading, 25%");
        }
        for name in [
            ".crdownload".into(),
            ".download".into(),
            "name.download".into(),
            format!("name.a.{uuid}.download"),
            format!("name..{uuid}.download"),
            format!("name.3.{}.download", uuid.replace('-', "0")),
            format!("name.3.{}.download", uuid.replace('a', "g")),
            "name.3.bad.download".into(),
            format!(".3.{uuid}.download"),
        ] {
            let p = dir.join(&name);
            std::fs::write(&p, b"x").unwrap();
            let e = entry(&p).unwrap();
            assert_eq!(e.downloading, None, "{name}");
            assert_eq!(e.label(), name);
        }
    }

    #[test]
    fn otalk_launchers_lose_their_actions_and_grouping_while_off() {
        use crate::{holder::asked, launchers};
        use olo_xdg::{experimental, launcher as xl};

        crate::test_language::in_language("en", || {
            asked::record();
            let dir = crate::test_dir::new("tracker-launchers");
            let menu = |e: &Entry| grouping_item(launchers::action_items(olo_kit::Menu::new(""), std::slice::from_ref(e)), Some(e));
            let body = "[Desktop Entry]\nType=Application\nName=Notebook\nExec=/bin/true\nX-Olo-Otalk=olo.otalk.notebook\nActions=Add;\n[Desktop Action Add]\nName=Add\nExec=/bin/true add\n";
            for file in ["olo.otalk.notebook.desktop", "Copy.desktop", "ordinary.desktop"] {
                let path = dir.path().join(file);
                let normal = file == "ordinary.desktop";
                let text = if normal { body.replace("X-Olo-Otalk=olo.otalk.notebook\n", "") } else { body.to_owned() };
                fs::write(&path, &text).unwrap();
                experimental::set_otalk_enabled(true);
                let app = xl::read(&path).unwrap();
                let permissions = xl::Permissions::from_entries(&[app], &dir.path().join("trust"));
                let read = LauncherRead { permissions: std::sync::OnceLock::from(permissions), apps: experimental::generation() };
                let item = entry_checked(&path, Some(&read)).unwrap().unwrap();
                let was = item.look();
                assert_eq!(item.shown().name.as_str(), "Notebook");
                assert!(menu(&item).find_action("launcher-action:Add").is_some());
                assert!(menu(&item).find_action("group-windows").is_some());

                experimental::set_otalk_enabled(false);
                assert_eq!(menu(&item).find_action("launcher-action:Add").is_some(), normal);
                assert_eq!(menu(&item).find_action("group-windows").is_some(), normal);
                if !normal {
                    assert!(app_id(&entry_on_worker(&path).unwrap()).is_none());
                }
                // A listing that began when enabled arrives after the switch.
                let mut visible = vec![item.clone()];
                let mut selection = olo_kit_base::list::ListState::default();
                selection.select(0);
                crate::model::replace_entries(&mut visible, &mut selection, vec![item], None, &mut Vec::new());
                assert!(selection.selected.contains(&0));
                let item = &visible[0];
                assert_eq!(item.shown().name.as_str(), if normal { "Notebook" } else { file });
                assert_eq!(item.shown().kind.as_str(), if normal { "Launcher" } else { "Text" });
                assert_eq!(crate::items::icon_of(item), if normal { "application" } else { "text" });
                assert_eq!(item.look() == was, normal);
                assert!(asked::into(&path).is_empty());
                experimental::set_otalk_enabled(true);
                refresh_launchers(&mut visible);
                refresh_launchers(&mut visible);
                assert_eq!(asked::into(&path), if normal { vec![] } else { vec!["reread"] });
                assert_eq!(fs::read_to_string(&path).unwrap(), text);
            }
        });
    }

    #[test]
    fn launcher_reads_wait_for_the_worker() {
        use crate::launchers::READS;
        let dir = crate::test_dir::new("tracker-reads");
        let p = dir.path().join("sam.desktop");
        std::fs::write(&p, "[Desktop Entry]\nType=Application\nName=Sam\nExec=/bin/true sam\n").unwrap();
        READS.set(0);
        let item = entry(&p).unwrap();
        let _ = list_quick(dir.path(), false).unwrap();
        assert_eq!(READS.get(), 0);
        let (fresh, _) = reachable(vec![item]);
        assert!(fresh[0].launcher.is_some());
        assert_eq!(READS.get(), 1);
    }

    #[test]
    fn launcher_hides_an_unapproved_name_and_icon() {
        let dir = crate::test_dir::new("tracker-unapproved");
        let icon = dir.path().join("picture.svg");
        std::fs::write(&icon, "<svg/>").unwrap();
        let p = dir.path().join("notes.desktop");
        std::fs::write(&p, format!("[Desktop Entry]\nType=Application\nName=Report.pdf\nIcon={}\nExec=/bin/true %k\n", icon.display())).unwrap();
        let items = list(dir.path(), false).unwrap();
        let item = items.iter().find(|e| e.path == p).unwrap();
        assert_eq!((item.label(), crate::items::icon_of(item)), ("notes.desktop", "application"));
        assert_eq!(item.shown().name.as_ref(), "notes.desktop");
        assert_eq!(item.launcher.as_ref().unwrap().entry.name, "Report.pdf");
    }

    /// A file cannot supply its own display name before approval, even
    /// when its program is missing. Other text files keep their kind.
    #[test]
    fn a_missing_launcher_is_marked_broken_and_plain_text_stays_text() {
        let scratch = crate::test_dir::new("olo-tracker-launchers");
        let dir = scratch.path();
        let app = "[Desktop Entry]\nType=Application\nName=Zeta Mail\nExec=/bin/sh --app-id=zeta\nIcon=no-such-icon-anywhere\n";
        std::fs::write(dir.join("chrome-zeta-Default.desktop"), app).unwrap();
        std::fs::write(dir.join("chrome-gone-Default.desktop"), app.replace("Zeta Mail", "Alpha Drive").replace("/bin/sh", "/nonexistent/chromium-browser.sh")).unwrap();
        std::fs::write(dir.join("notes.desktop"), "some text\n").unwrap();
        std::fs::write(dir.join("beta.txt"), "b").unwrap();
        let mut all = list(dir, false).unwrap();
        crate::model::sort_entries(&mut all, Some((crate::model::SortKey::Name, true)));
        let shown: Vec<_> = all.iter().map(|e| (e.label(), e.shown().kind.to_string(), crate::items::icon_of(e), e.faded())).collect();
        assert_eq!(
            shown,
            [
                ("beta.txt", "Text".to_owned(), "text", false),
                ("chrome-gone-Default.desktop", "Broken Launcher".to_owned(), "application", true),
                ("chrome-zeta-Default.desktop", "Launcher".to_owned(), "application", false),
                ("notes.desktop", "Text".to_owned(), "text", false),
            ]
        );
        assert_eq!(opener_name(&all[2]), None, "it opens as itself, not in StyledEdit");
        // Listed for the UI thread, none is read: each is the file it is.
        assert!(list_quick(dir, false).unwrap().iter().all(|e| e.launcher.is_none()));
    }

    /// A link is what it points to; one whose target is gone says "Broken
    /// Link", has no size (not its target's name's length) and can't be
    /// opened, saying why, as it is when it's opened.
    #[test]
    fn broken_links_say_so() {
        let scratch = crate::test_dir::new("links-");
        let dir = scratch.path();
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        let target = dir.join("notes.txt");
        std::fs::write(&target, b"hello").unwrap();
        let (good, bad) = (dir.join("good.txt"), dir.join("broken_link.txt"));
        std::os::unix::fs::symlink(&target, &good).unwrap();
        std::os::unix::fs::symlink(dir.join("does_not_exist_target.txt"), &bad).unwrap();
        let e = entry(&good).unwrap();
        assert!(e.is_link && !e.broken);
        assert!(e.ident.is_some());
        assert_ne!(e.ident, entry(&target).unwrap().ident);
        assert_eq!(e.ident, entry_on_worker(&good).unwrap().ident);
        assert_eq!((e.size, e.kind, e.size_text().as_str(), e.kind_text().as_str()), (5, Kind::Text, "5 bytes", "Text"));
        assert_eq!(link_problem(&good), None);
        assert_eq!(link_problem(&target), None, "not a link");
        let b = entry(&bad).unwrap();
        assert!(b.is_link && b.broken);
        assert_eq!((b.size, b.size_text().as_str(), b.kind_text().as_str()), (0, "—", "Broken Link"));
        assert_eq!((b.shown().size.as_str(), b.shown().kind.as_str()), ("—", "Broken Link"));
        assert_ne!(b.look(), entry(&good).unwrap().look());
        assert_eq!(opener_name(&b), None);
        let why = |paths: &[&Path]| cannot_open_text(&reachable(paths.iter().map(|p| entry(p).unwrap()).collect()).1);
        assert_eq!(why(&[&bad]).unwrap(), "“broken_link.txt” can’t be opened.\n\nThe item it points to is missing: “does_not_exist_target.txt”.");
        assert_eq!(why(&[&good]), None);
        // To another folder, written relative with "." and ".." through
        // folders that are there: that folder said too, as it is, not as
        // written.
        let far = dir.join("inner/far.txt");
        std::os::unix::fs::symlink("./../inner/../away/./x.txt", &far).unwrap();
        let (_, unopened) = reachable(vec![entry(&far).unwrap()]);
        assert_eq!(unopened[0].target.as_deref(), Some(dir.join("away/x.txt").as_path()));
        let text = cannot_open_text(&unopened).unwrap();
        assert!(text.ends_with(&format!("missing: “x.txt” in {}.", display_path(&dir.join("away")))), "{text}");
        // Through a folder that isn't there: ".." after it isn't the
        // folder it's in, so it's looked at and shown as written; and the
        // "notes.txt" it would name taken out, there and a file, doesn't
        // make it a link to a link.
        let odd = dir.join("odd.txt");
        std::os::unix::fs::symlink("missing-dir/../notes.txt", &odd).unwrap();
        let (_, unopened) = reachable(vec![entry(&odd).unwrap()]);
        assert_eq!(unopened[0].problem, LinkProblem::Missing);
        assert_eq!(unopened[0].target.as_deref(), Some(dir.join("missing-dir/../notes.txt").as_path()));
        // Gone itself since it was listed: said so, not opened as the row
        // it was; a file since a link to nothing: looked at as it is.
        let gone_link = dir.join("gone_link.txt");
        std::os::unix::fs::symlink(&target, &gone_link).unwrap();
        let listed = entry(&gone_link).unwrap();
        std::fs::remove_file(&gone_link).unwrap();
        let (fine, unopened) = reachable(vec![listed]);
        assert!(fine.is_empty() && unopened[0].problem == LinkProblem::Gone, "{unopened:?}");
        assert!(cannot_open_text(&unopened).unwrap().ends_with("It’s no longer there."));
        let plain = dir.join("plain.txt");
        std::fs::write(&plain, b"x").unwrap();
        let listed = entry(&plain).unwrap();
        assert!(!listed.is_link);
        std::fs::remove_file(&plain).unwrap();
        std::os::unix::fs::symlink(dir.join("nowhere.txt"), &plain).unwrap();
        let (fine, unopened) = reachable(vec![listed]);
        assert!(fine.is_empty() && unopened[0].problem == LinkProblem::Missing, "{unopened:?}");
        // Beside it, by "..": the same folder as the link's, so not said.
        let near = dir.join("inner/near.txt");
        std::os::unix::fs::symlink("../inner/gone.txt", &near).unwrap();
        assert!(why(&[&near]).unwrap().ends_with("is missing: “gone.txt”."));
        // As it is when opened, not as listed: back since, it opens; gone
        // since, it says so.
        let listed = entry(&bad).unwrap();
        std::fs::write(dir.join("does_not_exist_target.txt"), b"back").unwrap();
        let (fine, unopened) = reachable(vec![listed]);
        assert!(unopened.is_empty() && fine.len() == 1 && !fine[0].broken && fine[0].size == 4, "{fine:?}");
        let listed = entry(&good).unwrap();
        std::fs::remove_file(&target).unwrap();
        let (fine, unopened) = reachable(vec![listed]);
        assert!(fine.is_empty() && unopened[0].problem == LinkProblem::Missing);
        // A loop of links, and a folder this person may not go into.
        let looped = dir.join("loop.txt");
        std::os::unix::fs::symlink("loop.txt", &looped).unwrap();
        assert_eq!(link_problem(&looped).map(|(p, _)| p), Some(LinkProblem::Loop));
        // A link to a broken link: what it points to is there, a link to
        // what isn't.
        let chain = dir.join("chain.txt");
        std::os::unix::fs::symlink("inner/near.txt", &chain).unwrap();
        assert_eq!(
            why(&[&chain]).unwrap(),
            "“chain.txt” can’t be opened.\n\nThe link it points to, “near.txt” in inner, points to an item that’s missing.".replace("inner", &display_path(&dir.join("inner")))
        );
        let shut = dir.join("shut");
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(shut.join("secret.txt"), b"x").unwrap();
        let barred = dir.join("barred.txt");
        std::os::unix::fs::symlink(shut.join("secret.txt"), &barred).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        // (Root goes anywhere: there it isn't barred.)
        let barred_problem = link_problem(&barred).map(|(p, _)| p);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(barred_problem, Some(LinkProblem::NoPermission));
        }
        // Several: said together, once, and only those (`good`'s target
        // back).
        std::fs::write(&target, b"hello").unwrap();
        let two = why(&[&near, &far]).unwrap();
        assert_eq!(two, "“near.txt” and “far.txt” can’t be opened.\n\nThe items they point to are missing.");
        let three = why(&[&near, &far, &looped, &good]).unwrap();
        assert_eq!(three, "“near.txt” and 2 other links can’t be opened.\n\nThe items they point to are missing or can’t be reached.");
    }

    #[test]
    fn rex_home_relative_paths_reject_parent_traversal_and_non_utf8_local_components_roundtrip() {
        let home = PathBuf::from("rex://dev-box/~");
        assert!(starts_with_dir(Path::new("rex://dev-box/~/src/olo"), &home));
        assert_eq!(relative_segments(Path::new("rex://dev-box/~/src/olo"), &home), Some(vec!["src".to_owned(), "olo".to_owned()]));
        for elsewhere in ["rex://Dev-box/~/src", "armada://dev-box/~/src"] {
            assert!(!starts_with_dir(Path::new(elsewhere), &home));
            assert_eq!(relative_segments(Path::new(elsewhere), &home), None);
        }
        for path in ["rex://dev-box/~/../shared", "rex://dev-box/~/..", "rex://dev-box/~/link/../file", "rex://dev-box/~/src/../../etc", "rex://dev-box/~/src/.."] {
            assert!(!starts_with_dir(Path::new(path), &home), "{path}");
            assert_eq!(relative_segments(Path::new(path), &home), None, "{path}");
        }
        let hidden = Path::new("rex://dev-box/~/src/..foo");
        assert!(starts_with_dir(hidden, &home));
        assert_eq!(relative_segments(hidden, &home), Some(vec!["src".to_owned(), "..foo".to_owned()]));

        // Non-UTF-8 local column paths round-trip through relative_components + join_os.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let root = PathBuf::from("/tmp/root");
            let bad_seg = std::ffi::OsString::from_vec(b"dir-\xff".to_vec());
            let leaf = root.join(&bad_seg).join("sub");
            assert!(starts_with_dir(&leaf, &root));
            let comps = relative_components(&leaf, &root).unwrap();
            assert_eq!(comps, vec![bad_seg.clone(), std::ffi::OsString::from("sub")]);
            let rebuilt = comps.into_iter().fold(root.clone(), |at, c| join_os(&at, &c));
            assert_eq!(rebuilt, leaf);
        }

        // `list_local_cancellable` aborts promptly when `cancel` is already set —
        // even on an empty directory before `read_dir` runs.
        let scratch = crate::test_dir::new("cancel-list-");
        let dir = scratch.path();
        let counter = std::sync::atomic::AtomicU64::new(0);
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let err_empty = list_local_cancellable(dir, false, &counter, &cancel).unwrap_err();
        assert_eq!(err_empty.kind(), std::io::ErrorKind::Interrupted);
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let err = list_local_cancellable(dir, false, &counter, &cancel).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);

        // `olo_xdg::mime::for_path` and `fs::opener_name` never block on an extensionless FIFO.
        let fifo = dir.join("pipe");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path for mkfifo.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let probe = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let m = olo_xdg::mime::for_path(&probe);
            let op = entry(&probe).and_then(|e| opener_name(&e));
            let _ = tx.send((m, op));
        });
        // (One that blocks never answers: 30 s is only how long a thread may be kept waiting
        // for its turn on a busy computer.)
        let res = rx.recv_timeout(std::time::Duration::from_secs(30));
        if res.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let (_, op) = res.expect("mime::for_path / opener_name hung on FIFO");
        assert_eq!(op, None);
    }
}

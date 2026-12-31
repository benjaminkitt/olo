//! A host's home, as the app's file managers browse it (ARMADA-HOST-10): each host's
//! folders stream (`olo_armada_proto::folders`), opened when one of its file managers
//! first asks and let go a little after the last one closes (the app's [`let_go`]); the
//! views' `armada://HOST/~/…` paths reached through it ([`Armada`], the folder view's
//! `Remote` for them); a file opened fetched whole into the app's cache first, and a
//! program never; and what the views ask of the app handed to its window ([`Told`]).
//!
//! Nothing here runs on the window's thread but [`connected`], [`disconnected`],
//! [`let_go`], [`follow`] and what names an item to the host (`calls::sources`), none of
//! which waits on a host: a stream is opened, asked and read on the views' workers and
//! threads of its own.
//!
//! What is asked or offered of a host's files is of one [`Scope`]: its connection, however
//! often that is made again by itself, and never the one a host's edited address has.

use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::Shutdown,
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::{fs::DirBuilderExt as _, fs::OpenOptionsExt as _, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

use olo_armada_proto::{
    files::{FileAnswer, FileAsk, MAX_FILES_HEADER},
    folders::{self as fo, FolderAsk as Ask, FolderItem, FolderSaid as Said, ItemKind},
};
use olo_files::progress::CancelWake;
use olo_folder_view::{
    Entry, FolderAsk, SavedFolder, ViewMode,
    folder::{FolderWin, InPane},
    remote::{HostInfo, HostState, ListResult, Remote, StatResult},
    watch::Change,
};
use olo_kit_base::{
    promise::Of,
    tracker::{RemoteScheme, RexPath},
};
use olo_sync::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::transport::ArmadaConn;

#[path = "file_manager_calls.rs"]
pub(crate) mod calls;

/// How long a host may say nothing to an ask before it is given up.
const HOST_SILENT: Duration = crate::transfers::HOST_SILENT;

/// The copies of files opened, kept as Rex keeps its own (`prune_cache_versions`): at each
/// open, one not opened for a week goes, then the oldest while all of them hold more than
/// 512 MB; never the one just opened, nor one written in the last minute (another open's,
/// being written).
const OPENED_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const OPENED_MOST: u64 = 512 * 1024 * 1024;
const OPENED_FRESH: Duration = Duration::from_secs(60);

/// What a copy leaves of the room on its file system, at least: one that would leave less
/// isn't made.
const ROOM_KEPT: u64 = olo_armada_proto::files::home_upload::ROOM_KEPT;

/// A file manager of the app's: a host's home in a folder view, shown where a terminal
/// shows, as a row of its own in the side list.
pub struct FileManager {
    pub id: u64,
    /// Its host's id (its paths are `armada://ID/~/…`).
    pub host: String,
    pub tree_id: Option<String>,
    pub view: olo_kit::Child<FolderWin>,
    /// Where it is, as its row says: the deepest folder it shows (`~/src/olo`).
    pub place: String,
    /// What it keeps across a reload, as it last said; till it says (its view never drawn:
    /// one not yet shown, or its host's daemon older), the folder it opened at.
    saved: Option<SavedFolder>,
}

/// What the window keeps of a file manager across a reload or an upgrade.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Kept {
    pub host: String,
    #[serde(default)]
    pub tree_id: Option<String>,
    pub folder: SavedFolder,
}

/// `host`'s home, as a file manager's paths have it.
pub fn home_of(host: &str) -> PathBuf {
    at(host, "~").to_path_buf()
}

/// Where `path` is, as a row says it (`~/src/olo`).
fn place_of(path: &Path) -> String {
    RexPath::from_remote_path(path).map_or_else(|| "~".into(), |r| r.path)
}

impl FileManager {
    /// The folder it shows, as its row names it: its host's home and Trash by what they are.
    pub(crate) fn name(&self) -> String {
        match self.place.strip_prefix("~/") {
            None if self.place == "~" => olo_kit::words::tr("Home").to_owned(),
            Some(olo_armada_proto::folders::TRASH_FILES) => olo_kit::words::tr("Trash").to_owned(),
            _ => self.place.rsplit('/').next().unwrap_or(&self.place).to_owned(),
        }
    }

    /// A file manager of `host`'s (named `label`, its account's home `home`), at `path`
    /// (in its home), shown as `kept` says where it was kept; its view's asks to `to`.
    #[allow(clippy::too_many_arguments)]
    pub fn new<V: olo_kit::View>(to: &olo_kit::Messenger<Told>, host: &str, tree_id: Option<String>, label: &str, home: &str, path: PathBuf, view: ViewMode, hidden: bool, kept: Option<SavedFolder>, cx: &mut olo_kit::Cx<V>) -> FileManager {
        let id = new_view_id(to);
        // (What it may do there comes with its host's status: `ArmadaApp::build_file_manager_pane`.)
        let pane = InPane { within: home_of(host), within_full: home.to_owned(), changes: false, incoming_files: false, looks: false, finds: false, host: label.to_owned() };
        let (sort, location, selected) = kept.as_ref().map_or((None, None, Vec::new()), |f| (f.own_sort.then_some(f.sort), f.location_path(), f.selected_paths()));
        let place = place_of(location.as_deref().unwrap_or(&path));
        let kept = kept.or_else(|| {
            let sort = (olo_folder_view::model::SortKey::Name, true);
            Some(SavedFolder { path: path.clone(), path_bytes: None, location: None, location_bytes: None, size: (0, 0), view, sort, own_sort: false, selected: Vec::new(), selected_bytes: Vec::new() })
        });
        let view = cx.new_view(move |cx| {
            let mut w = FolderWin::in_pane(id, path, view, hidden, pane, cx);
            if sort.is_some() {
                w.sort = sort;
            }
            if location.is_some() || !selected.is_empty() {
                w.restore_columns(location.as_deref(), &selected);
            }
            w
        });
        FileManager { id, host: host.to_owned(), tree_id, view, place, saved: kept }
    }

    /// What its view said of itself ([`FolderAsk::Told`]) taken: where it is and what it
    /// keeps; the folders it shows (to follow).
    pub fn told(&mut self) -> Vec<PathBuf> {
        let Some(info) = olo_folder_view::info_of(self.id) else { return Vec::new() };
        self.place = place_of(info.folder.as_ref().and_then(SavedFolder::location_path).as_deref().unwrap_or(&info.path));
        self.saved = info.folder;
        info.watched
    }

    pub fn kept(&self) -> Option<Kept> {
        self.saved.clone().map(|folder| Kept { host: self.host.clone(), tree_id: self.tree_id.clone(), folder })
    }
}

/// The folders `watched` (its file managers' paths) as [`follow`] takes them: `~/…`, each
/// once, in the order given.
pub fn followed(watched: impl IntoIterator<Item = PathBuf>) -> Vec<String> {
    once_each(watched.into_iter().filter_map(|p| RexPath::from_remote_path(&p)).filter(|r| r.scheme == RemoteScheme::Armada).map(|r| r.path))
}

fn once_each(dirs: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    dirs.into_iter().filter(|dir| seen.insert(dir.clone())).collect()
}

/// What the views and the hosts' streams tell the app's window.
#[derive(Clone)]
pub enum Told {
    /// A view asked something of the app.
    Asked(Option<u64>, Handed),
    /// Folders followed on a host's connection changed.
    Changed(Scope, Arc<Vec<Change>>),
    /// A pane's own command, chosen in its menus (`upload`).
    Command(u64, String),
    /// Another app claimed a promise of a host's items: they're downloaded there.
    Claimed(Claimed),
}

/// A view's ask, taken once by the window (its messages are copied as they go; an ask
/// isn't something to copy).
#[derive(Clone)]
pub struct Handed(Arc<Mutex<Option<FolderAsk>>>);

impl Handed {
    pub fn take(&self) -> Option<FolderAsk> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// Where what is told goes: each view's ask to the window holding it, what isn't any one
/// view's to the window started last, and the hosts' changes to every window.
#[derive(Default)]
struct Windows {
    last: Option<olo_kit::Messenger<Told>>,
    all: Vec<olo_kit::Messenger<Told>>,
    by_view: HashMap<u64, olo_kit::Messenger<Told>>,
}

fn windows() -> &'static Mutex<Windows> {
    static WINDOWS: OnceLock<Mutex<Windows>> = OnceLock::new();
    WINDOWS.get_or_init(Mutex::default)
}

/// The view an ask is of, where it names one.
fn view_of(ask: &FolderAsk) -> Option<u64> {
    match ask {
        FolderAsk::Told(id) | FolderAsk::Closed(id) | FolderAsk::QuickLook(id) | FolderAsk::Look(id, _) | FolderAsk::GoIn { win: id, .. } | FolderAsk::Incoming { win: id, .. } => Some(*id),
        FolderAsk::Rename { win: Some(id), .. } | FolderAsk::Job { origin: Some(id), .. } | FolderAsk::UndoRedo(_, Some(id)) => Some(*id),
        _ => None,
    }
}

fn tell(told: Told) {
    let windows = windows().lock().unwrap_or_else(|e| e.into_inner());
    match &told {
        Told::Command(win, _) => {
            if let Some(to) = windows.by_view.get(win) {
                to.send(told.clone());
            }
        }
        Told::Claimed(_) => {
            if let Some(to) = windows.last.as_ref() {
                to.send(told.clone());
            }
        }
        Told::Changed(..) => {
            for to in &windows.all {
                to.send(told.clone());
            }
        }
        Told::Asked(of, _) => {
            let to = match of {
                Some(id) => windows.by_view.get(id),
                None => windows.last.as_ref(),
            };
            if let Some(to) = to {
                to.send(told.clone());
            }
        }
    }
}

/// A file manager's view's id, new in the program (the folder views share what each says
/// by it), its asks to go to `to`'s window.
pub fn new_view_id(to: &olo_kit::Messenger<Told>) -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    windows().lock().unwrap_or_else(|e| e.into_inner()).by_view.insert(id, to.clone());
    id
}

/// File manager `id`'s view is gone: nothing more is kept of it.
pub fn forget_view(id: u64) {
    windows().lock().unwrap_or_else(|e| e.into_inner()).by_view.remove(&id);
    olo_folder_view::shared().infos.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

/// A window holds file managers from now: what isn't one view's goes to `to`, and the
/// hosts' changes too.
pub fn start(to: olo_kit::Messenger<Told>) {
    {
        let mut windows = windows().lock().unwrap_or_else(|e| e.into_inner());
        windows.all.retain(olo_kit::Messenger::is_valid);
        windows.all.push(to.clone());
        windows.last = Some(to);
    }
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        olo_folder_view::set_holder(Held);
        olo_folder_view::remote::set(RemoteScheme::Armada, Armada);
    });
}

/// The app, as the folder views know it.
struct Held;

impl olo_folder_view::Holder for Held {
    fn ask(&self, ask: FolderAsk) {
        tell(Told::Asked(view_of(&ask), Handed(Arc::new(Mutex::new(Some(ask))))));
    }

    fn open_from(&self, win: u64, path: PathBuf, from: Option<PathBuf>) {
        let ask = FolderAsk::Open { path, from };
        tell(Told::Asked(Some(win), Handed(Arc::new(Mutex::new(Some(ask))))));
    }

    /// (A file manager's state is kept with the window's: `SavedWindowState`.)
    fn saved(&self, _: SavedFolder) -> Option<String> {
        None
    }

    /// A host's items copied or cut: their addresses (pasted in a File Manager of the same
    /// host, a copy or a move there), and a promise to make them where another app pastes
    /// them ([`promised`]).
    fn clip_of(&self, paths: &[PathBuf], cut: Option<&[Entry]>) -> Option<olo_kit_base::clipboard::Clip> {
        let (host, _) = host_items(paths)?;
        let promise = promised(&host, paths, if cut.is_some() { Of::Cut } else { Of::Copy }, cut.unwrap_or_default(), None);
        with_promise(paths, cut.is_some(), promise.unwrap_or_default())
    }

    /// A drag of a host's items offers their promise too, made where they are dropped.
    fn drag_extra(&self, paths: &[PathBuf]) -> Vec<(String, Arc<[u8]>)> {
        let Some((host, _)) = host_items(paths) else { return Vec::new() };
        let Some(bytes) = promised(&host, paths, Of::Drag, &[], None).unwrap_or_default().and_then(|p| serde_json::to_vec(&p.offer).ok()) else { return Vec::new() };
        vec![(olo_kit_base::promise::MIME.to_owned(), bytes.into())]
    }

    fn connection_of(&self, dir: &Path) -> Option<u64> {
        connection_of(dir)
    }

    fn pane_command(&self, win: u64, command: &str) {
        tell(Told::Command(win, command.to_owned()));
    }
}

/// `paths` for the clipboard, `cut` or copied, with the `promise` other apps have of them.
fn with_promise(paths: &[PathBuf], cut: bool, promise: Option<olo_kit_base::promise::Promise>) -> Option<olo_kit_base::clipboard::Clip> {
    let mut clip = olo_kit_base::clipboard::files(paths, cut);
    if let Some(promise) = promise {
        clip.insert(0, (olo_kit_base::promise::MIME.to_owned(), serde_json::to_vec(&promise.offer).ok()?.into()));
    }
    Some(clip)
}

/// `paths` as copied, for the clipboard in place of clip `id`: None once something else was
/// copied or cut in a File Manager, whose promise stays good.
pub(crate) fn clip_in_place_of(id: u64, paths: &[PathBuf]) -> Option<olo_kit_base::clipboard::Clip> {
    let (host, _) = host_items(paths)?;
    with_promise(paths, false, promised(&host, paths, Of::Copy, &[], Some(id)).ok()?)
}

/// `paths`, where all are items of one host's home: its id, and each path from home.
fn host_items(paths: &[PathBuf]) -> Option<(String, Vec<String>)> {
    let mut host = None;
    let mut items = Vec::new();
    for path in paths {
        let rex = RexPath::from_remote_path(path).filter(|r| r.scheme == RemoteScheme::Armada)?;
        if host.get_or_insert_with(|| rex.host.clone()) != &rex.host {
            return None;
        }
        items.push(rex.path);
    }
    Some((host?, items))
}

/// A promise of `paths` (items of `host`'s home): an app they're pasted or dropped in
/// claims it with the folder they go to, and this app downloads them there
/// ([`Told::Claimed`]); cut (`shown`: as the view shows them), then puts them in the host's
/// Trash. Copied or cut, they are [`Clip`]'s from now, also where no app can be promised them:
/// in place of clip `instead_of` alone, where one is given ([`Newer`], and nothing changes,
/// once another is the last).
fn promised(host: &str, paths: &[PathBuf], of: Of, shown: &[Entry], instead_of: Option<u64>) -> Result<Option<olo_kit_base::promise::Promise>, Newer> {
    let items = paths
        .iter()
        .map(|p| {
            let selected = olo_folder_view::shared().infos.lock().unwrap_or_else(|e| e.into_inner()).values().find_map(|i| i.selected.clone().filter(|e| e.path == *p));
            olo_kit_base::promise::Offered { name: olo_folder_view::fs::leaf_name(p), folder: selected.as_ref().is_some_and(|e| e.is_dir), size: selected.filter(|e| !e.is_dir).map(|e| e.size) }
        })
        .collect();
    let label = label_of(host);
    let (scope, paths) = (scope(host), paths.to_vec());
    // (Each as the person saw it when it was cut: what is there by the time it is pasted may
    // be another's.)
    let cut = (of == Of::Cut).then(|| calls::cut_sources(host, &paths, shown));
    #[cfg(test)]
    promising();
    // (The promise a new one takes the place of ends as it is made: both change under the
    // clip's lock, so two copies at once leave one of them whole.)
    let mut last = (of != Of::Drag).then(clip);
    if instead_of.is_some_and(|id| last.as_ref().and_then(|last| last.as_ref()).is_none_or(|last| last.id != id)) {
        return Err(Newer);
    }
    let promise = scope.clone().and_then(|scope| {
        let (paths, cut) = (paths.clone(), cut.clone());
        olo_kit_base::promise::promise(of, &label, items, move |claim| {
            tell(Told::Claimed(Claimed(Arc::new(Mutex::new(Some((scope.clone(), paths.clone(), cut.clone(), claim)))))));
        })
    });
    if let Some(last) = &mut last {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let token = promise.as_ref().map(|p| p.offer.token.clone());
        **last = scope.map(|scope| Clip { id: NEXT.fetch_add(1, Ordering::Relaxed), scope, paths, token, cut, state: CutState::Free });
    }
    Ok(promise)
}

/// Something else was copied or cut since.
struct Newer;

/// What a test does right before a promise takes the place of the last.
#[cfg(test)]
pub(crate) static PROMISING: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

#[cfg(test)]
fn promising() {
    let act = PROMISING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(act) = act {
        act();
    }
}

/// What another app's sentence, or one about the clipboard, calls `host`: the person's name
/// for it. (This computer has none that a sentence takes: its own, as its stream said it.)
pub(crate) fn label_of(host: &str) -> String {
    let given = names().lock().unwrap_or_else(|e| e.into_inner()).get(host).cloned();
    let own = || link(host).ok().and_then(|l| l.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|s| s.name.clone()));
    given.or_else(own).unwrap_or_else(|| host.to_owned())
}

/// The items of a host's last copied or cut in one of its File Managers, and of which
/// connection they are. The clipboard has them by their addresses alone, which another
/// computer has too once the host's address is edited: a paste moves or copies them only
/// where it is of these ([`paste_of`]).
struct Clip {
    id: u64,
    scope: Scope,
    paths: Vec<PathBuf>,
    /// The promise other apps have of them.
    token: Option<String>,
    /// Cut: each as it was then, or why one can't be named to the host.
    cut: Option<Result<Vec<fo::Source>, String>>,
    state: CutState,
}

/// What has come of a Cut in File Managers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CutState {
    Free,
    /// A paste is moving it.
    Held,
    /// Some of it has moved, or nobody knows.
    Spent,
}

fn clip() -> olo_sync::MutexGuard<'static, Option<Clip>> {
    static CLIP: Mutex<Option<Clip>> = Mutex::new(None);
    CLIP.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a paste of a host's items in one of its own File Managers does.
pub(crate) enum Paste {
    /// They were copied.
    Copy,
    /// They were cut: these are moved, and no other paste has them meanwhile.
    Cut(CutHeld, Vec<fo::Source>),
    /// A paste is moving them already.
    Moving,
    /// They aren't what was last copied or cut of this connection, or have moved since.
    Gone,
    /// One of those cut can't be named to the host, and why.
    Refused(String),
}

/// What pasting `paths` in a File Manager of `scope` does, `cut` as the clipboard says.
pub(crate) fn paste_of(scope: &Scope, paths: &[PathBuf], cut: bool) -> Paste {
    let mut last = clip();
    let Some(clip) = last.as_mut().filter(|clip| clip.scope == *scope && clip.paths == paths && clip.cut.is_some() == cut) else { return Paste::Gone };
    let sources = match &clip.cut {
        None => return Paste::Copy,
        Some(Err(why)) => return Paste::Refused(why.clone()),
        Some(Ok(sources)) => sources.clone(),
    };
    match clip.state {
        CutState::Free => {}
        CutState::Held => return Paste::Moving,
        CutState::Spent => return Paste::Gone,
    }
    let held = match &clip.token {
        Some(token) => match olo_kit_base::promise::hold(token) {
            Some(held) => Some(held),
            None => return Paste::Gone,
        },
        None => None,
    };
    clip.state = CutState::Held;
    Paste::Cut(CutHeld { id: clip.id, token: clip.token.clone(), held }, sources)
}

/// A Cut while one paste moves it: no other paste and no other app has it, and it is there
/// to paste again once this is let go with nothing moved.
pub(crate) struct CutHeld {
    pub(crate) id: u64,
    pub(crate) token: Option<String>,
    held: Option<olo_kit_base::promise::Held>,
}

impl CutHeld {
    /// Some of it has moved, or may have: it can't be pasted again.
    pub(crate) fn spent(mut self) {
        self.now(CutState::Spent);
        if let Some(held) = self.held.take() {
            held.use_up();
        }
    }

    fn now(&self, state: CutState) {
        if let Some(clip) = clip().as_mut().filter(|clip| clip.id == self.id && clip.state == CutState::Held) {
            clip.state = state;
        }
    }
}

impl Drop for CutHeld {
    fn drop(&mut self) {
        self.now(CutState::Free);
    }
}

/// What a promise is of (one connection of its host's), its items, what each was where they
/// were cut (or why one can't be named to the host), and the claim.
type ClaimOf = (Scope, Vec<PathBuf>, Option<Result<Vec<fo::Source>, String>>, olo_kit_base::promise::Claim);

/// A promise claimed, taken once by the window.
#[derive(Clone)]
pub struct Claimed(Arc<Mutex<Option<ClaimOf>>>);

impl Claimed {
    pub fn take(&self) -> Option<ClaimOf> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// A host's files as one connection reaches them: the same while the app connects again by
/// itself, another once the person disconnected the host or edited its address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    pub(crate) host: String,
    number: u64,
}

/// The number of the connection remote folder `dir` is on now.
pub(crate) fn connection_of(dir: &Path) -> Option<u64> {
    let rex = RexPath::from_remote_path(dir).filter(|r| r.scheme == RemoteScheme::Armada)?;
    scope(&rex.host).map(|scope| scope.number)
}

/// `host`'s now: none where it isn't connected.
pub(crate) fn scope(host: &str) -> Option<Scope> {
    link(host).ok().map(|l| l.scope.clone())
}

impl Scope {
    /// A connection of `host`'s that isn't there.
    #[cfg(test)]
    pub(crate) fn for_test(host: &str) -> Scope {
        Scope { host: host.to_owned(), number: 0 }
    }

    /// Whether it is still its host's.
    pub(crate) fn is_current(&self) -> bool {
        scope(&self.host).as_ref() == Some(self)
    }

    fn link(&self) -> Result<Arc<Link>, String> {
        link(&self.host).and_then(|l| if l.scope == *self { Ok(l) } else { Err(not_connected()) })
    }

    /// Its folders stream, opened if it isn't.
    fn session(&self) -> Result<Arc<Session>, String> {
        session_of(&*self.link()?)
    }
}

fn not_connected() -> String {
    olo_kit::tr!("This host isn’t connected.").to_owned()
}

/// An item of a folder a view shows, as the host last said it.
struct Listed {
    ident: Option<fo::Ident>,
    /// Its name is as shown. (One that isn't UTF-8 is shown with its odd bytes replaced, and
    /// what is shown may be another's name.)
    text: bool,
}

/// The items of the folders shown, by folder (`~/…`) and name.
type Shown = Arc<Mutex<HashMap<String, HashMap<String, Listed>>>>;

/// `items` of `dir` as they are now, those it had `kept` or not.
fn show(shown: &Shown, dir: &str, items: &[FolderItem], kept: bool) {
    let mut shown = shown.lock().unwrap_or_else(|e| e.into_inner());
    if !kept {
        shown.insert(dir.to_owned(), HashMap::with_capacity(items.len()));
    }
    let Some(names) = shown.get_mut(dir) else { return };
    for item in items {
        let text = item.raw.is_none() && names.get(&item.name).is_none_or(|other| other.text);
        names.insert(item.name.clone(), Listed { ident: item.ident, text });
    }
}

/// A host this app is connected to, as its file managers reach it.
struct Link {
    scope: Scope,
    conn: Arc<ArmadaConn>,
    /// The full path of its account's home, as its status said.
    home: String,
    shown: Shown,
    /// Folders made there that Undo isn't told of yet.
    made: Mutex<HashMap<PathBuf, fo::Ident>>,
    /// Its folders stream, while one is open.
    session: Mutex<Option<Arc<Session>>>,
    /// Held while its stream is opened: one opening at a time, the other asks waiting for it.
    opening: Mutex<()>,
    /// The folders its file managers and other windows show (`~/…`), those that matter most
    /// first, followed on each stream opened.
    followed: Mutex<Vec<String>>,
    /// The folders being listed now (`~/…`, one a listing): followed till each is, whatever
    /// the views say meanwhile ([`Listing`]).
    listing: Mutex<Vec<String>>,
    /// Folders shown that one being listed took the place of, the host following no more
    /// at once: what changed in them since isn't known.
    displaced: Mutex<Vec<String>>,
    /// Its connection ended and the app is connecting again: said so, not asked.
    reconnecting: AtomicBool,
}

/// The names the person gave the hosts whose files are shown, by their ids: what another app
/// says a host's items promised to it are from.
fn names() -> &'static Mutex<HashMap<String, String>> {
    static NAMES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    NAMES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The person calls `host` `name` (none for this computer).
pub(crate) fn named(host: &str, name: Option<String>) {
    let mut names = names().lock().unwrap_or_else(|e| e.into_inner());
    match name {
        Some(name) if names.get(host) != Some(&name) => drop(names.insert(host.to_owned(), name)),
        Some(_) => {}
        None => drop(names.remove(host)),
    }
}

fn hosts() -> &'static Mutex<HashMap<String, Arc<Link>>> {
    static HOSTS: OnceLock<Mutex<HashMap<String, Arc<Link>>>> = OnceLock::new();
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn link(host: &str) -> Result<Arc<Link>, String> {
    hosts().lock().unwrap_or_else(|e| e.into_inner()).get(host).cloned().ok_or_else(not_connected)
}

/// `host` (its id) is connected through `conn`, its account's home at `home`: what its file
/// managers ask goes there, a stream of the last connection's let go.
pub fn connected(host: &str, conn: Arc<ArmadaConn>, home: &str) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut hosts = hosts().lock().unwrap_or_else(|e| e.into_inner());
    let (scope, followed) = match hosts.get(host) {
        Some(last) => (last.scope.clone(), last.followed.lock().unwrap_or_else(|e| e.into_inner()).clone()),
        None => (Scope { host: host.to_owned(), number: NEXT.fetch_add(1, Ordering::Relaxed) }, Vec::new()),
    };
    let link = Link {
        scope,
        conn,
        home: home.to_owned(),
        shown: Shown::default(),
        made: Mutex::default(),
        session: Mutex::new(None),
        opening: Mutex::new(()),
        followed: Mutex::new(followed),
        listing: Mutex::default(),
        displaced: Mutex::default(),
        reconnecting: AtomicBool::new(false),
    };
    hosts.insert(host.to_owned(), Arc::new(link));
}

/// `host`'s connection ended and the app is connecting again: its stream let go, and its
/// file managers' host said to be reconnecting until [`connected`] or [`disconnected`].
pub fn reconnecting(host: &str) {
    if let Ok(link) = link(host) {
        link.reconnecting.store(true, Ordering::Release);
        link.session.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

/// `host` isn't connected now: its stream let go, its file managers' asks said so.
pub fn disconnected(host: &str) {
    hosts().lock().unwrap_or_else(|e| e.into_inner()).remove(host);
}

/// No file manager of `host`'s is open now: its stream let go (opened again by the next
/// one's first ask).
pub fn let_go(host: &str) {
    if let Ok(link) = link(host) {
        link.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        link.followed.lock().unwrap_or_else(|e| e.into_inner()).clear();
        link.shown.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// The folders `host`'s file managers show now (`~/…`, as their paths have them, those that
/// matter most first), followed there: what changes in them is told ([`Told::Changed`]).
/// The host follows [`fo::MAX_FOLLOWED`] at most, so the last of more aren't.
pub fn follow(host: &str, dirs: Vec<String>) {
    let Ok(link) = link(host) else { return };
    {
        let mut followed = link.followed.lock().unwrap_or_else(|e| e.into_inner());
        if *followed == dirs && link.displaced.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return;
        }
        let gone: Vec<String> = followed.iter().filter(|dir| !dirs.contains(dir)).cloned().collect();
        let mut shown = link.shown.lock().unwrap_or_else(|e| e.into_inner());
        for dir in gone {
            shown.remove(&dir);
        }
        followed.clone_from(&dirs);
    }
    if let Some(session) = link.session.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        link.say_followed(&session);
    }
}

impl Link {
    /// Says on `session` what it follows: the folders its file managers show, and those
    /// being listed. Under the listing's lock, said as it is made: one made before a
    /// listing began and said after it left that folder unfollowed while it was listed.
    /// Those that one listed had displaced are followed again where there is room, and
    /// listed again by the views that show them.
    fn say_followed(&self, session: &Session) {
        let back: Vec<Change> = {
            let listing = self.listing.lock().unwrap_or_else(|e| e.into_inner());
            let wanted = self.wanted(&listing);
            session.follow(&wanted);
            let followed = self.followed.lock().unwrap_or_else(|e| e.into_inner());
            let mut displaced = self.displaced.lock().unwrap_or_else(|e| e.into_inner());
            displaced.retain(|dir| followed.contains(dir));
            let back = displaced.extract_if(.., |dir| wanted.contains(dir));
            back.map(|dir| Change::Rescan(at(&self.scope.host, &dir).to_path_buf())).collect()
        };
        if !back.is_empty() {
            tell(Told::Changed(self.scope.clone(), Arc::new(back)));
        }
    }

    /// Those in `listing` and the folders shown, once each, as many as the host follows.
    fn wanted(&self, listing: &[String]) -> Vec<String> {
        let followed = self.followed.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirs = once_each(listing.iter().chain(followed.iter()).cloned());
        dirs.truncate(fo::MAX_FOLLOWED);
        dirs
    }

    /// The view's path `rex` as the host's stream names it, from home.
    fn relative(&self, rex: &RexPath) -> Result<String, String> {
        fo::relative_to_home(&rex.path, &self.home).ok_or_else(|| olo_kit::tr!("Only your home on this host can be shown here.").to_owned())
    }

    /// The item a view shows at `rex`: its path from home, and its identity where the folder
    /// it is in is shown. An item whose own name can't be said as text is refused: asked
    /// for by the name it is shown as, the host would take another for it.
    fn item(&self, rex: &RexPath) -> Result<fo::Source, String> {
        let path = self.relative(rex)?;
        let (dir, name) = rex.path.rsplit_once('/').unwrap_or(("", &rex.path));
        let shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let listed = shown.get(dir).and_then(|names| names.get(name));
        if !listed.map_or_else(|| !name.contains(char::REPLACEMENT_CHARACTER), |item| item.text) {
            return Err(olo_kit::tr!("“{}” has a name that can’t be sent to the host.", name));
        }
        Ok(fo::Source { path, ident: listed.and_then(|item| item.ident) })
    }
}

/// A folder being listed on a host's stream, followed there from before its listing is
/// asked till it is back: the host's watch is in place once it has read the ask to follow,
/// before it reads the next. (Followed only once its view showed it, a file made between
/// the listing's read and that word was never shown, 2026-12-09.) A change told while it
/// is listed has its view list it again (`olo_folder_view`'s `dirty`).
struct Listing {
    link: Arc<Link>,
    session: Arc<Session>,
    dir: String,
    /// Its listing is back, for a view to show.
    listed: bool,
}

impl Listing {
    fn begin(link: &Arc<Link>, session: &Arc<Session>, dir: &str) -> Listing {
        let mut listing = link.listing.lock().unwrap_or_else(|e| e.into_inner());
        let before = link.wanted(&listing);
        listing.push(dir.to_owned());
        if !before.iter().any(|d| d == dir) {
            let now = link.wanted(&listing);
            session.follow(&now);
            let followed = link.followed.lock().unwrap_or_else(|e| e.into_inner());
            let out = before.into_iter().filter(|d| !now.contains(d) && followed.contains(d));
            link.displaced.lock().unwrap_or_else(|e| e.into_inner()).extend(out);
        }
        drop(listing);
        Listing { link: link.clone(), session: session.clone(), dir: dir.to_owned(), listed: false }
    }
}

impl Drop for Listing {
    /// (Listed, it is followed on till the views next say what they show: a folder a view
    /// shows stays followed with no gap, and one it doesn't is let go then. Given up, what
    /// has no room for it is followed again now, whichever listing of the folder took its
    /// place: no view has anything new to say.)
    fn drop(&mut self) {
        {
            let mut listing = self.link.listing.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = listing.iter().position(|d| *d == self.dir) {
                listing.remove(at);
            }
        }
        let displaced = || !self.link.displaced.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        if !self.listed && displaced() {
            self.link.say_followed(&self.session);
        }
    }
}

/// `host`'s folders stream, opened if it isn't (on the asking worker: never the window's).
fn session(host: &str) -> Result<Arc<Session>, String> {
    session_of(&*link(host)?)
}

fn session_of(link: &Link) -> Result<Arc<Session>, String> {
    // (Not over the connection that ended: refused at once, the view saying it connects.)
    if link.reconnecting.load(Ordering::Acquire) {
        return Err(olo_kit::words::tr("Connecting again…").to_owned());
    }
    let _one = link.opening.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = link.session.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|s| !s.shared.ended.load(Ordering::Acquire)) {
        return Ok(session);
    }
    let session = Arc::new(Session::open(link)?);
    link.say_followed(&session);
    *link.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.clone());
    Ok(session)
}

/// One host's folders stream: its asks written in order by a thread of its own, what it
/// says read by another and handed to the ask it answers.
struct Session {
    /// The full path of the host's account's home, as it said.
    home: String,
    /// The host's own name, as it said (what a `file:` address of its own names).
    name: String,
    next: AtomicU64,
    shared: Arc<Shared>,
    /// Each a whole line.
    asks: mpsc::Sender<Vec<u8>>,
    /// The stream, shut when the session is let go: its threads end with it.
    stream: UnixStream,
}

/// What a session's reader shares with those asking.
#[derive(Default)]
struct Shared {
    waiting: Mutex<HashMap<u64, Arc<Waiter>>>,
    ended: AtomicBool,
}

impl Shared {
    fn to(&self, id: u64, said: Said) {
        if let Some(waiter) = self.waiting.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
            waiter.put(said);
        }
    }

    /// The stream ended: every ask waiting is told.
    fn end(&self) {
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        for waiter in self.waiting.lock().unwrap_or_else(|e| e.into_inner()).values() {
            waiter.end();
        }
    }
}

impl Session {
    fn open(link: &Link) -> Result<Session, String> {
        let stream = link.conn.open_folders()?;
        let _ = stream.set_read_timeout(Some(HOST_SILENT));
        let mut from = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        let older = || olo_kit::tr!("This host’s Olo Agent Armada is older: update it to see its files.").to_owned();
        let (home, name) = match read_said(&mut from) {
            Ok(Some(Said::Hello { home, host })) => (home, host),
            Ok(Some(Said::Refused { words, .. })) => return Err(olo_kit_base::words::of_said(&words)),
            _ => return Err(older()),
        };
        // (Said when there's something to say: a folder followed changes whenever it does.)
        let _ = stream.set_read_timeout(None);
        let shared = Arc::new(Shared::default());
        let (asks, to_write) = mpsc::channel::<Vec<u8>>();
        let write_shared = shared.clone();
        let mut out = stream.try_clone().map_err(|e| e.to_string())?;
        std::thread::Builder::new()
            .name("armada-folders-out".into())
            .spawn(move || {
                for line in to_write {
                    if out.write_all(&line).is_err() {
                        // The host can still have its sending side open.
                        // Wake every request and the reader here.
                        write_shared.end();
                        let _ = out.shutdown(Shutdown::Both);
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let (read_shared, shown, scope) = (shared.clone(), link.shown.clone(), link.scope.clone());
        std::thread::Builder::new()
            .name("armada-folders-in".into())
            .spawn(move || {
                loop {
                    match read_said(&mut from) {
                        Ok(Some(said)) => heard(&scope, &read_shared, &shown, said),
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
                read_shared.end();
            })
            .map_err(|e| e.to_string())?;
        Ok(Session { home, name, next: AtomicU64::new(1), shared, asks, stream })
    }

    /// An ask sent, its answers to come to the waiter given.
    fn ask(&self, make: impl FnOnce(u64) -> Ask) -> Result<Asked<'_>, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let waiter = Arc::new(Waiter::new()?);
        self.shared.waiting.lock().unwrap_or_else(|e| e.into_inner()).insert(id, waiter.clone());
        // (After it is waiting: an end said before it is seen here.)
        if self.shared.ended.load(Ordering::Acquire) {
            waiter.end();
        }
        let asked = Asked { session: self, id, waiter };
        self.say(&make(id))?;
        Ok(asked)
    }

    /// `ask` sent, where the host would read it: one longer than its bound is refused here,
    /// in words, rather than there with nothing said to the ask it was.
    fn say(&self, ask: &Ask) -> Result<(), String> {
        let mut line = serde_json::to_vec(ask).map_err(|e| e.to_string())?;
        if line.len() > fo::MAX_ASK {
            return Err(olo_kit::tr!("The names of these items are too long to send together. Choose fewer.").to_owned());
        }
        line.push(b'\n');
        if self.shared.ended.load(Ordering::Acquire) || self.asks.send(line).is_err() {
            self.shared.end();
            let _ = self.stream.shutdown(Shutdown::Both);
            return Err(olo_kit::tr!("The connection to this host ended.").to_owned());
        }
        Ok(())
    }

    fn follow(&self, dirs: &[String]) {
        let dirs = dirs.iter().filter_map(|d| fo::relative_to_home(d, &self.home)).collect();
        let _ = self.say(&Ask::Follow { dirs });
    }

    /// `path` (a `~/…` path of a view's) as the stream names it.
    fn relative(&self, path: &str) -> Result<String, String> {
        fo::relative_to_home(path, &self.home).ok_or_else(|| olo_kit::tr!("Only your home on this host can be shown here.").to_owned())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// An ask of a session's, waiting for its answers; no longer waited for when dropped.
struct Asked<'a> {
    session: &'a Session,
    id: u64,
    waiter: Arc<Waiter>,
}

impl Asked<'_> {
    /// What is said to it next: none where the stream ended, the host said nothing for
    /// [`HOST_SILENT`], or `cancel` was set (the ask taken back on the host too).
    fn next(&self, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<Said, String> {
        match self.waiter.next(cancel, wake) {
            Ok(said) => Ok(said),
            Err(Gone::Cancelled) => {
                let _ = self.session.say(&Ask::Cancel { id: self.id });
                Err("cancelled".into())
            }
            Err(Gone::Ended) => Err(olo_kit::tr!("The connection to this host ended.").to_owned()),
            Err(Gone::Silent) => Err(olo_kit::tr!("The host said nothing for {} seconds.", HOST_SILENT.as_secs())),
        }
    }
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.session.shared.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}

/// Why an ask's answers stopped coming.
enum Gone {
    Ended,
    Silent,
    Cancelled,
}

/// Where an ask's answers wait for it: woken by an eventfd as each comes, so waiting for
/// one, or for the ask to be cancelled, costs nothing.
struct Waiter {
    said: Mutex<VecDeque<Said>>,
    ended: AtomicBool,
    arrived: OwnedFd,
}

impl Waiter {
    fn new() -> Result<Waiter, String> {
        // SAFETY: eventfd returns a new descriptor or -1.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: fd is a new descriptor of ours.
        Ok(Waiter { said: Mutex::new(VecDeque::new()), ended: AtomicBool::new(false), arrived: unsafe { OwnedFd::from_raw_fd(fd) } })
    }

    fn put(&self, said: Said) {
        self.said.lock().unwrap_or_else(|e| e.into_inner()).push_back(said);
        self.ring();
    }

    fn end(&self) {
        self.ended.store(true, Ordering::Release);
        self.ring();
    }

    fn ring(&self) {
        let one: u64 = 1;
        // SAFETY: eight bytes written to an eventfd of ours.
        let _ = unsafe { libc::write(self.arrived.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    fn next(&self, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<Said, Gone> {
        let since = Instant::now();
        let mut wake_fd = wake.and_then(CancelWake::raw_fd).unwrap_or(-1);
        loop {
            if let Some(said) = self.said.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
                return Ok(said);
            }
            if self.ended.load(Ordering::Acquire) {
                return Err(Gone::Ended);
            }
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(Gone::Cancelled);
            }
            let left = HOST_SILENT.saturating_sub(since.elapsed());
            if left.is_zero() {
                return Err(Gone::Silent);
            }
            let mut fds = [libc::pollfd { fd: self.arrived.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 }];
            // SAFETY: two pollfds of ours (a negative fd is passed over).
            unsafe { libc::poll(fds.as_mut_ptr(), 2, i32::try_from(left.as_millis()).unwrap_or(i32::MAX)) };
            // (A wake with nothing cancelled is another's: not waited on again.)
            if fds[1].revents != 0 && !cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                wake_fd = -1;
            }
            let mut rung = 0u64;
            // SAFETY: eight bytes read from an eventfd of ours (non-blocking).
            let _ = unsafe { libc::read(self.arrived.as_raw_fd(), (&raw mut rung).cast(), 8) };
        }
    }
}

/// A line the daemon said: none for one this build doesn't read (a newer daemon's);
/// `Err` where the stream ended or said more in a line than any line is.
fn read_said(from: &mut BufReader<UnixStream>) -> Result<Option<Said>, ()> {
    let mut line = Vec::new();
    match from.by_ref().take(fo::MAX_SAID as u64 + 1).read_until(b'\n', &mut line) {
        Ok(0) | Err(_) => return Err(()),
        Ok(_) if !line.ends_with(b"\n") => return Err(()),
        Ok(_) => {}
    }
    Ok(serde_json::from_slice(&line).ok())
}

/// `said`, as `host`'s stream would have it now.
#[cfg(test)]
pub(crate) fn host_says(host: &str, said: Said) {
    let link = link(host).expect("a host connected");
    heard(&link.scope, &Shared::default(), &link.shown, said);
}

/// What the stream said, given to what it is for (`shown`: what the views show, as it is
/// now).
fn heard(scope: &Scope, shared: &Shared, shown: &Shown, said: Said) {
    let host = &scope.host;
    match said {
        Said::Items { id, .. }
        | Said::Listed { id, .. }
        | Said::Info { id, .. }
        | Said::Refused { id: Some(id), .. }
        | Said::Made { id, .. }
        | Said::Renamed { id, .. }
        | Said::Working { id, .. }
        | Said::Part { id, .. }
        | Said::Conflicts { id, .. }
        | Said::Done { id, .. }
        | Said::Trashed { id, .. }
        | Said::Found { id, .. }
        | Said::FindProgress { id, .. }
        | Said::FindDone { id, .. } => shared.to(id, said),
        Said::Changed { dir, items, gone, relist } => {
            let place = from_home(&dir);
            if let Some(names) = shown.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&place) {
                names.retain(|name, _| !gone.contains(name));
            }
            show(shown, &place, &items, true);
            tell(Told::Changed(scope.clone(), Arc::new(changes(host, &dir, items, gone, relist))));
        }
        Said::Refused { id: None, code, .. } => tracing::warn!("{host}'s folders stream refused: {code}"),
        Said::Hello { .. } => {}
    }
}

/// `dir` (as the stream names it, from home) as a view's path has it: `~`, `~/a/b`.
fn from_home(dir: &str) -> String {
    let dir = dir.trim_matches('/');
    if dir.is_empty() { "~".into() } else { format!("~/{dir}") }
}

fn at(host: &str, path: &str) -> RexPath {
    RexPath::new(host, path).with_scheme(RemoteScheme::Armada)
}

/// What changed in `dir` on `host`, as the views take changes.
fn changes(host: &str, dir: &str, items: Vec<FolderItem>, gone: Vec<String>, relist: bool) -> Vec<Change> {
    let place = from_home(dir);
    let folder = at(host, &place).to_path_buf();
    if relist {
        return vec![Change::Rescan(folder)];
    }
    let came = items.into_iter().map(|item| {
        let entry = entry(host, &place, item);
        Change::Item { dir: folder.clone(), path: entry.path.clone(), entry: Some(entry) }
    });
    let went = gone.into_iter().map(|name| Change::Item { dir: folder.clone(), path: at(host, &place).join(&name).to_path_buf(), entry: None });
    came.chain(went).collect()
}

fn file_time(ms: Option<i64>) -> Option<SystemTime> {
    let ms = ms?;
    let span = Duration::from_millis(ms.unsigned_abs());
    if ms < 0 { SystemTime::UNIX_EPOCH.checked_sub(span) } else { SystemTime::UNIX_EPOCH.checked_add(span) }
}

/// Item `item` of folder `place` (`~/…`) on `host`, as a view shows it.
fn entry(host: &str, place: &str, item: FolderItem) -> Entry {
    let is_dir = item.kind == ItemKind::Folder;
    let unfollowed = matches!(item.kind, ItemKind::Out | ItemKind::Broken);
    Entry {
        path: at(host, place).join(&item.name).to_path_buf(),
        // (A link not followed has a link's own mode, every x bit set: what it is, by its
        // name alone.)
        kind: olo_kit_base::files::kind_for_name(&item.name, is_dir, if unfollowed { 0 } else { item.mode }),
        is_dir,
        is_link: item.link.is_some(),
        broken: unfollowed,
        size: if is_dir { 0 } else { item.size },
        modified: file_time(item.modified_ms),
        mode: item.mode,
        name: item.name,
        app_icon: None,
        downloading: None,
        leads_out: if item.kind == ItemKind::Out { item.link.clone() } else { None },
        ident: item.ident.map(|ident| (ident.dev, ident.ino)),
        launcher: None,
        shown: Default::default(),
    }
}

/// What is at `path` (from home) on `host`'s stream: where it really is (from home), and
/// its item, if anything is there.
fn info(session: &Session, path: String, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<(String, Option<FolderItem>), String> {
    let asked = session.ask(|id| Ask::Stat { id, path, details: false })?;
    loop {
        match asked.next(cancel, wake)? {
            Said::Info { path, item, .. } => return Ok((path, item)),
            Said::Refused { words, .. } => return Err(olo_kit_base::words::of_said(&words)),
            _ => {}
        }
    }
}

/// What `host` has at `path` (full, or from home: `~/…`), as its file managers ask it, on
/// a worker (request 89: a path a terminal's text names, under a person's click): where it
/// is as they name it (`~/…`) and whether it is a folder; none where nothing is, or where
/// `on` (the host a `file:` address names: `""` or `localhost` for its own) is another.
/// Why it couldn't be asked, in words: the host not connected, its daemon older than file
/// managers, a path out of its home.
pub fn look(host: &str, path: &str, on: Option<&str>) -> Result<Option<crate::terminal_view::FoundPath>, String> {
    let session = session(host)?;
    if on.is_some_and(|on| !olo_rex_term::links::authority_matches_host(on, &[&session.name])) {
        return Ok(None);
    }
    let (found, item) = info(&session, session.relative(path)?, None, None)?;
    Ok(item.map(|item| crate::terminal_view::FoundPath { path: from_home(&found), folder: item.kind == ItemKind::Folder }))
}

/// `path` (`~/…`) on `host`, as a file manager's view names it (`armada://HOST/~/…`).
pub fn view_path(host: &str, path: &str) -> PathBuf {
    at(host, path).to_path_buf()
}

/// The folder views' way to a host's home (`armada://HOST/~/…`).
struct Armada;

impl Armada {
    /// What is in folder `rex`, for a view to show: followed from before it is read.
    fn listed(rex: &RexPath, hidden: bool, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<ListResult, String> {
        let link = link(&rex.host)?;
        let session = session_of(&link)?;
        let mut followed = Listing::begin(&link, &session, &rex.path);
        let listed = Self::items(&link.scope, &session, rex, hidden, cancel, wake)?;
        followed.listed = true;
        Ok(listed)
    }

    /// What is in folder `rex` of `scope`, on `session`: nothing is said of what was that
    /// connection's once its host is another computer.
    fn items(scope: &Scope, session: &Session, rex: &RexPath, hidden: bool, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<ListResult, String> {
        let dir = session.relative(&rex.path)?;
        let asked = session.ask(|id| Ask::List { id, dir, hidden })?;
        let mut items = Vec::new();
        loop {
            match asked.next(cancel, wake)? {
                Said::Items { items: page, .. } => items.extend(page),
                Said::Listed { dir, free_bytes, .. } => {
                    let resolved = from_home(&dir);
                    show(&scope.link()?.shown, &resolved, &items, false);
                    let entries = items.into_iter().map(|item| entry(&rex.host, &resolved, item)).collect();
                    return Ok(ListResult { host: rex.host.clone(), resolved, free_bytes, omitted_names: 0, entries });
                }
                Said::Refused { words, .. } => return Err(olo_kit_base::words::of_said(&words)),
                _ => {}
            }
        }
    }

    fn looked_at(rex: &RexPath, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<StatResult, String> {
        let link = link(&rex.host)?;
        let session = session_of(&link)?;
        let (path, item) = info(&session, session.relative(&rex.path)?, cancel, wake)?;
        link.scope.link()?;
        let resolved = from_home(&path);
        let entry = item.map(|item| {
            let (parent, name) = resolved.rsplit_once('/').unwrap_or(("~", "~"));
            Entry { name: if resolved == "~" { "~".into() } else { name.to_owned() }, path: at(&rex.host, &resolved).to_path_buf(), ..entry(&rex.host, parent, item) }
        });
        Ok(StatResult {
            host: rex.host.clone(),
            resolved,
            exists: entry.is_some(),
            entry,
            link_target: None,
            endpoint_id: None,
            dev: None,
            ino: None,
            size: None,
            mtime_secs: None,
            mtime_nanos: None,
            ctime_secs: None,
            ctime_nanos: None,
            lstat_dev: None,
            lstat_ino: None,
            lstat_size: None,
            lstat_mtime_secs: None,
            lstat_mtime_nanos: None,
            lstat_ctime_secs: None,
            lstat_ctime_nanos: None,
        })
    }
}

/// Said where a file manager asks a host for a change its stream doesn't make: a new
/// file written whole (a template, a clipping), or a rename into another folder (a move
/// goes as a job).
fn not_yet() -> String {
    olo_kit::tr!("Files on a host aren’t changed from here yet.").to_owned()
}

impl Remote for Armada {
    /// (A host's files are reached from its own row in the app: there's no list of hosts.)
    fn hosts(&self) -> Result<Vec<HostInfo>, String> {
        Ok(Vec::new())
    }

    fn host_state(&self, host: &str) -> HostState {
        match link(host) {
            Ok(link) if link.reconnecting.load(Ordering::Acquire) => HostState::Reconnecting,
            Ok(_) => HostState::Connected,
            Err(_) => HostState::Disconnected,
        }
    }

    fn list(&self, rex: &RexPath, hidden: bool) -> Result<ListResult, String> {
        Self::listed(rex, hidden, None, None)
    }

    fn list_cancellable(&self, rex: &RexPath, hidden: bool, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<ListResult, String> {
        Self::listed(rex, hidden, Some(cancel), wake)
    }

    fn stat(&self, rex: &RexPath) -> Result<StatResult, String> {
        Self::looked_at(rex, None, None)
    }

    fn stat_cancellable(&self, rex: &RexPath, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<StatResult, String> {
        Self::looked_at(rex, Some(cancel), wake)
    }

    fn mkdir(&self, rex: &RexPath, unique: bool) -> Result<(RexPath, Option<Entry>), String> {
        let link = link(&rex.host)?;
        let session = session_of(&link)?;
        let (dir, name) = rex.path.rsplit_once('/').ok_or_else(not_yet)?;
        let dir = session.relative(dir)?;
        let asked = session.ask(|id| Ask::MakeFolder { id, dir, name: name.to_owned(), unique })?;
        loop {
            match asked.next(None, None)? {
                Said::Made { path, item, .. } => {
                    let place = from_home(&path);
                    let parent = place.rsplit_once('/').map_or("~", |(parent, _)| parent).to_owned();
                    let made = at(&rex.host, &place);
                    if let Some(ident) = item.as_ref().and_then(|item| item.ident) {
                        link.made.lock().unwrap_or_else(|e| e.into_inner()).insert(made.to_path_buf(), ident);
                    }
                    return Ok((made, item.map(|item| entry(&rex.host, &parent, item))));
                }
                Said::Refused { words, .. } => return Err(olo_kit_base::words::of_said(&words)),
                _ => {}
            }
        }
    }

    /// (A name in its own folder: a move to another goes as a job, `home_ops`.)
    fn rename(&self, from: &RexPath, to: &RexPath, _: bool) -> Result<RexPath, String> {
        let link = link(&from.host)?;
        let session = session_of(&link)?;
        let (dir, _) = from.path.rsplit_once('/').ok_or_else(not_yet)?;
        let (to_dir, name) = to.path.rsplit_once('/').ok_or_else(not_yet)?;
        if dir != to_dir {
            return Err(not_yet());
        }
        let item = link.item(from)?;
        let asked = session.ask(|id| Ask::Rename { id, path: item.path, name: name.to_owned(), ident: item.ident })?;
        loop {
            match asked.next(None, None)? {
                Said::Renamed { path, .. } => return Ok(at(&from.host, &from_home(&path))),
                Said::Refused { words, .. } => return Err(olo_kit_base::words::of_said(&words)),
                _ => {}
            }
        }
    }

    fn write_file(&self, _: &RexPath, _: bool, _: &[u8]) -> Result<RexPath, String> {
        Err(not_yet())
    }

    fn read_to_cache(&self, rex: &RexPath) -> Result<PathBuf, String> {
        fetch(rex, &crate::config::account_file(olo_xdg::cache_dir().join("armada-open")))
    }
}

/// A name safe as one part of a path here (a host's id, a name on it).
fn sanitized(name: &str) -> String {
    let name: String = name.chars().map(|c| if c == '/' || c == '\0' { '_' } else { c }).collect();
    if name.is_empty() || name == "." || name == ".." { format!("_{name}") } else { name }
}

/// Said of a program on a host, which isn't opened from here.
fn a_program() -> String {
    olo_kit::tr!("a program on a host isn’t run from here").to_owned()
}

/// The file at `rex`, copied whole under `opened` (the app's cache: a folder a host, kept to
/// its owner) to be opened: checked against the host's SHA-256 of it, readable by its owner
/// only, never runnable; a program never.
fn fetch(rex: &RexPath, opened: &Path) -> Result<PathBuf, String> {
    let link = link(&rex.host)?;
    let session = session_of(&link)?;
    // (What it is, from the host, before a byte comes: and where it really is, the copy
    // named from that, never from what was asked, `..` and all.)
    let (path, item) = info(&session, link.item(rex)?.path, None, None)?;
    let item = item.ok_or_else(|| olo_kit::tr!("It isn’t there any more.").to_owned())?;
    if item.kind == ItemKind::Out {
        return Err(olo_kit::tr!("Only your home on this host can be shown here.").to_owned());
    }
    // (By its kind: a photo from a disk that marks every file runnable is a photo.)
    if matches!(olo_kit_base::files::kind_for_name(&item.name, false, item.mode), olo_kit_base::files::Kind::Executable | olo_kit_base::files::Kind::Application) {
        return Err(a_program());
    }
    let mut dest = opened.join(sanitized(&rex.host));
    for part in path.split('/').filter(|p| !p.is_empty()) {
        dest.push(sanitized(part));
    }
    let folder = dest.parent().map(PathBuf::from).ok_or_else(|| olo_kit::tr!("It isn’t there any more.").to_owned())?;
    room_for(opened, &item.name, item.size)?;

    let stream = link.conn.open_files(FileAsk::HomeGet { path })?;
    let _ = stream.set_read_timeout(Some(HOST_SILENT));
    let mut from = BufReader::new(stream);
    let answer = read_answer(&mut from)?;
    if !answer.ok {
        return Err(olo_kit_base::words::of_said(&answer.why()));
    }
    // (What comes is what the host says now: it may have grown since it was looked at.)
    room_for(opened, &item.name, answer.size)?;
    let part = folder.join(format!(".{}.olo-part-{}", dest.file_name().map(|n| n.to_string_lossy().chars().take(40).collect::<String>()).unwrap_or_default(), olo_armada_proto::new_id()));
    let kept = (|| -> Result<(), String> {
        // (Made just before its file: the copies' bounds take folders left empty.)
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder).map_err(|e| e.to_string())?;
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part).map_err(|e| e.to_string())?;
        let mut hash = sha2::Sha256::new();
        let (mut got, mut buf) = (0u64, vec![0u8; 64 * 1024]);
        while got < answer.size {
            let want = usize::try_from((answer.size - got).min(buf.len() as u64)).unwrap_or(buf.len());
            let n = from.read(&mut buf[..want]).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(olo_kit::tr!("The connection to this host ended.").to_owned());
            }
            hash.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            got += n as u64;
        }
        let last = read_answer(&mut from)?;
        let ours: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if !last.ok {
            return Err(olo_kit_base::words::of_said(&last.why()));
        }
        if last.size != answer.size || last.sha256.as_deref() != Some(ours.as_str()) {
            return Err(olo_kit::tr!("the host’s copy isn’t what was sent (its size or its SHA-256 differs)").to_owned());
        }
        file.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&part, &dest).map_err(|e| e.to_string())
    })();
    if let Err(why) = kept {
        let _ = std::fs::remove_file(&part);
        return Err(why);
    }
    // (And by what it is, now that it's here: a script without its runnable bit is one.)
    if crate::saving::runs_code(&dest) {
        let _ = std::fs::remove_file(&dest);
        return Err(a_program());
    }
    prune_opened(opened, &dest, OPENED_MOST);
    Ok(dest)
}

/// Whether a copy of `size` bytes of `name` may be made under `opened`: refused, in words
/// with its size, where it would leave its file system less than [`ROOM_KEPT`].
fn room_for(opened: &Path, name: &str, size: u64) -> Result<(), String> {
    let Some((free, _)) = opened.ancestors().find(|at| at.exists()).and_then(olo_folder_view::fs::fs_space) else { return Ok(()) };
    if size.saturating_add(ROOM_KEPT) > free {
        let (size, free) = (olo_kit_base::files::format_size(size), olo_kit_base::files::format_size(free));
        return Err(olo_kit::tr!("“{}” is {}: more than this computer has room for ({} free).", name, size, free).to_owned());
    }
    Ok(())
}

/// The copies under `opened` held to their bounds ([`OPENED_KEPT`], `most`): those not
/// opened for a week go, then the oldest while they hold more than `most`; never `just` (the
/// copy just written, however big), nor one written in the last [`OPENED_FRESH`]. Links in
/// it are neither followed nor removed; folders left empty go.
fn prune_opened(opened: &Path, just: &Path, most: u64) {
    fn walk(dir: &Path, files: &mut Vec<(PathBuf, u64, SystemTime)>, folders: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(md) = std::fs::symlink_metadata(&path) else { continue };
            if md.is_dir() {
                walk(&path, files, folders);
                folders.push(path);
            } else if md.is_file() {
                files.push((path, md.len(), md.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
            }
        }
    }
    let (mut files, mut folders) = (Vec::new(), Vec::new());
    walk(opened, &mut files, &mut folders);
    let now = SystemTime::now();
    let age = |at: SystemTime| now.duration_since(at).unwrap_or_default();
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    files.sort_by_key(|(_, _, at)| *at);
    for (path, len, at) in files {
        if path == just || age(at) < OPENED_FRESH || (total <= most && age(at) <= OPENED_KEPT) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
    // (Each after what was in it: one emptied goes with its folder.)
    for folder in folders {
        let _ = std::fs::remove_dir(folder);
    }
}

fn read_answer(from: &mut BufReader<UnixStream>) -> Result<FileAnswer, String> {
    let mut line = String::new();
    from.by_ref().take(MAX_FILES_HEADER as u64).read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|_| olo_kit::tr!("The connection to this host ended.").to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::{AuthLevel, UserIdentity, files::FileHeader};
    use std::os::unix::{fs::PermissionsExt as _, net::UnixListener};

    use crate::test_dir::TestDir;

    /// A file a host serves: the path asked, where it is found, its item's mode (none: a link
    /// out of home), its bytes, and the SHA-256 the host says of them (none: theirs).
    type Served = (&'static str, &'static str, u32, &'static [u8], Option<&'static str>);

    /// A file the host says is an exabyte, more than any computer has room for.
    const HUGE: &str = "films/huge.iso";

    #[test]
    fn file_manager_keeps_signed_dates_and_missing_times_distinct() {
        use olo_folder_view::model::{SortKey, sort_entries};
        use serde_json::json;
        use std::time::UNIX_EPOCH;

        let dir = TestDir::new("file-times");
        let sock = dir.join("d.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let host = std::thread::spawn(move || {
            let (mut out, _) = listener.accept().unwrap();
            out.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut lines = BufReader::new(out.try_clone().unwrap()).lines();
            assert!(lines.next().unwrap().unwrap().starts_with("FOLDERS "));
            writeln!(out, "{}", json!({"said":"hello","home":"/home/sam","host":"dates"})).unwrap();
            for line in lines {
                match serde_json::from_str::<Ask>(&line.unwrap()).unwrap() {
                    Ask::Follow { .. } => {}
                    Ask::List { id, dir, .. } => {
                        // Older replies can omit the time entirely.
                        let items = json!([
                            {"name":"epoch", "kind":"file", "modified_ms":0},
                            {"name":"late", "kind":"file", "modified_ms":1},
                            {"name":"b", "kind":"file", "modified_ms":-2},
                            {"name":"a", "kind":"file", "modified_ms":-1},
                            {"name":"unknown", "kind":"file"}
                        ]);
                        writeln!(out, "{}", json!({"said":"items","id":id,"items":items})).unwrap();
                        writeln!(out, "{}", json!({"said":"listed","id":id,"dir":dir,"count":5})).unwrap();
                    }
                    Ask::Stat { id, path, details: true } => {
                        let details = json!({"created_ms":-2001,"trashed_from":"~/b","deleted_ms":-1});
                        writeln!(out, "{}", json!({"said":"info","id":id,"path":path,"details":details})).unwrap();
                    }
                    _ => panic!("unexpected folder request"),
                }
            }
        });
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let id = "folder-dates";
        connected(id, Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }), "/home/sam");
        let mut entries = Armada.list(&at(id, "~"), true).unwrap().entries;
        sort_entries(&mut entries, Some((SortKey::Modified, true)));
        let times: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.modified)).collect();
        let ms = Duration::from_millis(1);
        let info = calls::details(&scope(id).unwrap(), &at(id, "~/b").to_path_buf()).unwrap();
        disconnected(id);
        host.join().unwrap();
        assert_eq!(times, [("unknown", None), ("b", Some(UNIX_EPOCH - ms * 2)), ("a", Some(UNIX_EPOCH - ms)), ("epoch", Some(UNIX_EPOCH)), ("late", Some(UNIX_EPOCH + ms))]);
        assert_eq!(info.created, Some(UNIX_EPOCH - ms * 2_001));
        assert_eq!(info.trashed, Some(("~/b".into(), Some(UNIX_EPOCH - ms))));
    }

    #[test]
    fn a_failed_folders_write_releases_every_pending_request() {
        let dir = TestDir::new("files-write");
        let sock = dir.join("d.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let (end, wait) = mpsc::channel();
        let host = std::thread::spawn(move || {
            let (mut out, _) = listener.accept().unwrap();
            out.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            BufReader::new(&out).read_line(&mut String::new()).unwrap();
            // Keep sending open so only the writer sees the failure.
            out.shutdown(Shutdown::Read).unwrap();
            let hello = Said::Hello { home: "/home/sam".into(), host: "build-box".into() };
            writeln!(out, "{}", serde_json::to_string(&hello).unwrap()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).is_ok()
        });
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let id = "folders-write";
        connected(id, Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }), "/home/sam");
        let stream = Session::open(&link(id).unwrap()).unwrap();
        let answer = stream.ask(|id| Ask::Stat { id, path: "notes".into(), details: false }).and_then(|ask| ask.next(None, None));
        let sent = stream.say(&Ask::Follow { dirs: Vec::new() });
        let _ = end.send(());
        disconnected(id);
        assert!(host.join().unwrap(), "the app waited for the host to close its other end");
        assert!(answer.is_err() && sent.is_err());
    }

    /// The size the host says `at` is.
    fn said_size(at: &str, bytes: &[u8]) -> u64 {
        if at == HUGE { 1 << 60 } else { bytes.len() as u64 }
    }

    /// A host's daemon over a made-up home, as a file manager reaches it: its folders stream
    /// (Stat alone) and a file's stream (`home_get`), for the files `served`.
    fn host(sock: &Path, served: Vec<Served>) {
        let listener = UnixListener::bind(sock).unwrap();
        let served = Arc::new(served);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let served = served.clone();
                std::thread::spawn(move || {
                    let mut out = stream.try_clone().unwrap();
                    let mut from = BufReader::new(stream);
                    let mut first = String::new();
                    from.read_line(&mut first).unwrap();
                    let say = |out: &mut UnixStream, line: String| out.write_all(format!("{line}\n").as_bytes()).is_ok();
                    if first.starts_with("FOLDERS ") {
                        say(&mut out, serde_json::to_string(&Said::Hello { home: "/home/sam".into(), host: "build-box".into() }).unwrap());
                        for line in from.lines().map_while(Result::ok) {
                            let Ok(Ask::Stat { id, path, .. }) = serde_json::from_str::<Ask>(&line) else { continue };
                            let said = match served.iter().find(|s| s.0 == path) {
                                Some(&(_, at, 0, bytes, _)) => Said::Info {
                                    id,
                                    path: at.into(),
                                    item: Some(FolderItem { name: path.clone(), kind: ItemKind::Out, mode: 0o120777, link: Some("/etc/passwd".into()), size: bytes.len() as u64, ..FolderItem::default() }),
                                    details: None,
                                },
                                Some(&(_, at, mode, bytes, _)) => Said::Info {
                                    id,
                                    path: at.into(),
                                    item: Some(FolderItem { name: at.rsplit('/').next().unwrap().into(), kind: ItemKind::File, mode, size: said_size(at, bytes), ..FolderItem::default() }),
                                    details: None,
                                },
                                None => Said::Info { id, path, item: None, details: None },
                            };
                            say(&mut out, serde_json::to_string(&said).unwrap());
                        }
                    } else if let Some(header) = first.strip_prefix("FILES ") {
                        let FileHeader { ask: FileAsk::HomeGet { path }, .. } = serde_json::from_str(header).unwrap() else { return };
                        let Some(&(_, at, _, bytes, sha)) = served.iter().find(|s| s.1 == path) else { return };
                        let sha = sha.map_or_else(|| sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect(), str::to_owned);
                        say(&mut out, serde_json::to_string(&FileAnswer { ok: true, size: said_size(at, bytes), ..FileAnswer::default() }).unwrap());
                        out.write_all(bytes).unwrap();
                        say(&mut out, serde_json::to_string(&FileAnswer { ok: true, size: bytes.len() as u64, sha256: Some(sha), ..FileAnswer::default() }).unwrap());
                    }
                });
            }
        });
    }

    /// With as many folders followed as a host follows, one that can't be listed gives its
    /// place back to the one that made way for it, listed once or twice at the same time.
    /// (Fault: that one was followed no more, so its window no longer showed what changed in
    /// it.)
    #[test]
    fn a_folder_that_cannot_be_listed_leaves_the_others_followed() {
        use crate::home_ops::tests::{HANG_GUARD, Host, file_manager};
        let _lint = olo_kit::lint::Lint::new();
        let dir = TestDir::new("files-followed");
        let last = Arc::new(Mutex::new(String::new()));
        // (By whole lines: two can come in one read, and one in two.)
        let (saying, read) = (last.clone(), Mutex::new(Vec::new()));
        let host = Host::start(
            &dir,
            Arc::new(move |from_app, bytes| {
                let mut read = read.lock().unwrap();
                read.extend_from_slice(if from_app { bytes } else { &[] });
                let whole = read.iter().rposition(|&b| b == b'\n').map_or(0, |end| end + 1);
                let lines = String::from_utf8_lossy(&read.drain(..whole).collect::<Vec<_>>()).into_owned();
                if let Some(line) = lines.lines().rfind(|line| line.contains("\"follow\"")) {
                    *saying.lock().unwrap() = line.to_owned();
                }
                true
            }),
        );
        std::fs::create_dir(host.home.join("shown")).unwrap();
        let id = "files-followed";
        let (window, _) = file_manager(id, &host, "shown");
        olo_kit::lint::settle(&window);
        follow(id, (0..fo::MAX_FOLLOWED).map(|n| format!("~/d{n}")).collect());
        let all = format!("\"d{}\"", fo::MAX_FOLLOWED - 1);
        let until = |what: &str, wanted: &dyn Fn(&str) -> bool| {
            let until = Instant::now() + HANG_GUARD;
            while !wanted(&last.lock().unwrap()) {
                assert!(Instant::now() < until, "{what}: {}", last.lock().unwrap());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        until("not all of them were followed", &|said| said.contains(&all));
        let gone = RexPath::new(id, "~/gone").with_scheme(RemoteScheme::Armada);
        assert!(Armada::listed(&gone, false, None, None).is_err());
        until("the last of them is followed no more", &|said| said.contains(&all) && !said.contains("\"gone\""));
        let of = link(id).unwrap();
        let session = session_of(&of).unwrap();
        let [first, second] = [(); 2].map(|()| Listing::begin(&of, &session, "~/new"));
        until("the one listed twice isn’t followed", &|said| said.contains("\"new\"") && !said.contains(&all));
        drop(first);
        drop(second);
        until("the last of them is followed no more after two", &|said| said.contains(&all) && !said.contains("\"new\""));
        window.close();
    }

    /// A file opened from a host is a copy in the app's cache, named by where the host found
    /// it (a link's target, not the link asked), its bytes checked against the host's SHA-256
    /// and kept to its owner; a program (runnable, or by what it is), a link out of home, a
    /// copy whose bytes aren't what the host said, or one bigger than the room this computer
    /// has are refused and nothing is left of them.
    #[test]
    fn a_file_opened_is_a_checked_copy_and_a_program_never() {
        let dir = TestDir::new("open-test");
        let (sock, opened) = (dir.join("d.sock"), dir.join("cache"));
        host(
            &sock,
            vec![
                ("notes-link", "docs/notes.txt", 0o100644, b"hello", None),
                ("run", "bin/run", 0o100755, b"\x7fELF", None),
                ("build.sh", "build.sh", 0o100644, b"#!/bin/sh\necho hi\n", None),
                ("harbour.jpg", "harbour.jpg", 0o100755, b"a photo", None),
                ("away", "away", 0, b"", None),
                ("bent.txt", "bent.txt", 0o100644, b"what came", Some("0000000000000000000000000000000000000000000000000000000000000000")),
                ("huge.iso", HUGE, 0o100644, b"", None),
            ],
        );
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let host_id = "open-test";
        connected(host_id, Arc::new(ArmadaConn::LocalUnix { sock_path: sock.clone(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }), "/home/sam");
        let open = |path: &str| fetch(&at(host_id, &format!("~/{path}")), &opened);

        let copy = open("notes-link").expect("a file opened");
        assert_eq!(copy, opened.join(host_id).join("docs/notes.txt"), "not named by where the host found it");
        assert_eq!(std::fs::read(&copy).unwrap(), b"hello");
        assert_eq!(std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(copy.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);

        assert!(open("harbour.jpg").is_ok(), "a photo from a disk that marks every file runnable was taken for a program");
        for (path, why) in [("run", "a program on a host isn’t run from here"), ("build.sh", "a program on a host isn’t run from here"), ("away", "Only your home on this host can be shown here.")] {
            assert_eq!(open(path), Err(why.to_owned()), "{path}");
        }
        assert!(open("bent.txt").is_err_and(|e| e.contains("SHA-256")), "a copy that isn't what the host sent was kept");
        let huge = open("huge.iso");
        assert!(huge.as_ref().is_err_and(|e| e.starts_with("“huge.iso” is ") && e.contains("more than this computer has room for")), "an exabyte was taken: {huge:?}");
        let mut left: Vec<String> = Vec::new();
        for entry in walk(&opened.join(host_id)) {
            left.push(entry.strip_prefix(opened.join(host_id)).unwrap().to_string_lossy().into_owned());
        }
        assert_eq!(left, ["docs/notes.txt", "harbour.jpg"], "something refused was left in the cache");
        disconnected(host_id);
    }

    /// The copies opened are bounded: one not opened for a week goes, then the oldest while
    /// they hold more than the most; never the one just opened (bigger than the most itself),
    /// nor one written in the last minute (another open's), nor what a link in the cache
    /// leads to; a folder left empty goes.
    #[test]
    fn copies_opened_go_by_age_and_by_size_and_never_the_one_just_opened() {
        let dir = TestDir::new("opened-test");
        let opened = dir.join("cache");
        let now = SystemTime::now();
        let put = |at: &Path, len: usize, days: f64| {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, vec![b'x'; len]).unwrap();
            std::fs::File::options().write(true).open(at).unwrap().set_modified(now - Duration::from_secs_f64(days * 86_400.0)).unwrap();
            at.to_path_buf()
        };
        let stale = put(&opened.join("build-box/old/report.pdf"), 10, 8.0);
        let oldest = put(&opened.join("build-box/a.txt"), 400, 3.0);
        let older = put(&opened.join("build-box/b.txt"), 400, 2.0);
        let writing = put(&opened.join("other-box/.c.txt.olo-part-1"), 400, 0.0);
        let just = put(&opened.join("build-box/films/big.iso"), 2_000, 0.0);
        let outside = put(&dir.join("outside.txt"), 10, 30.0);
        std::os::unix::fs::symlink(&outside, opened.join("build-box/away")).unwrap();

        prune_opened(&opened, &just, 2_900);
        let left: Vec<PathBuf> = walk(&opened);
        assert!(!stale.exists() && !opened.join("build-box/old").exists(), "a copy not opened for a week was kept, or its folder");
        assert!(!oldest.exists(), "the oldest was kept over the most");
        assert!(older.exists() && writing.exists() && just.exists(), "more went than the most asks: {left:?}");
        assert!(outside.exists() && opened.join("build-box/away").symlink_metadata().is_ok(), "a link in the cache was followed or taken");

        // (Over the most with only the one just opened and one being written: both stay.)
        prune_opened(&opened, &just, 0);
        assert!(!older.exists() && writing.exists() && just.exists(), "{:?}", walk(&opened));
    }

    /// Every file under `dir`.
    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() { out.extend(walk(&path)) } else { out.push(path) }
        }
        out.sort();
        out
    }
}

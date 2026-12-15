//! A host's home, as the app's file managers browse it (ARMADA-HOST-10): each host's
//! folders stream (`olo_armada_proto::folders`), opened when one of its file managers
//! first asks and let go a little after the last one closes (the app's [`let_go`]); the
//! views' `armada://HOST/~/…` paths reached through it ([`Armada`], the folder view's
//! `Remote` for them); a file opened fetched whole into the app's cache first, and a
//! program never; and what the views ask of the app handed to its window ([`Told`]).
//!
//! Nothing here runs on the window's thread but [`connected`], [`disconnected`],
//! [`let_go`] and [`follow`], none of which waits on a host: a stream is opened, asked and
//! read on the views' workers and threads of its own.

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
use olo_kit_base::tracker::{RemoteScheme, RexPath};
use olo_sync::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::transport::ArmadaConn;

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
    /// A file manager of `host`'s (named `label`, its account's home `home`), at `path`
    /// (in its home), shown as `kept` says where it was kept; its view's asks to `to`.
    #[allow(clippy::too_many_arguments)]
    pub fn new<V: olo_kit::View>(to: &olo_kit::Messenger<Told>, host: &str, tree_id: Option<String>, label: &str, home: &str, path: PathBuf, view: ViewMode, hidden: bool, kept: Option<SavedFolder>, cx: &mut olo_kit::Cx<V>) -> FileManager {
        let id = new_view_id(to);
        let pane = InPane { within: home_of(host), within_full: home.to_owned(), changes: false, incoming_files: false, host: label.to_owned() };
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

/// The folders `watched` (its file managers' paths) as [`follow`] takes them: `~/…`.
pub fn followed(watched: impl IntoIterator<Item = PathBuf>) -> Vec<String> {
    let mut dirs: Vec<String> = watched.into_iter().filter_map(|p| RexPath::from_remote_path(&p)).filter(|r| r.scheme == RemoteScheme::Armada).map(|r| r.path).collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// What the views and the hosts' streams tell the app's window.
#[derive(Clone)]
pub enum Told {
    /// A view asked something of the app.
    Asked(Option<u64>, Handed),
    /// Folders followed changed.
    Changed(Arc<Vec<Change>>),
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
        _ => None,
    }
}

fn tell(told: Told) {
    let windows = windows().lock().unwrap_or_else(|e| e.into_inner());
    match &told {
        Told::Changed(_) => {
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
}

/// A host this app is connected to, as its file managers reach it.
struct Link {
    conn: Arc<ArmadaConn>,
    /// Its folders stream, while one is open.
    session: Mutex<Option<Arc<Session>>>,
    /// Held while its stream is opened: one opening at a time, the other asks waiting for it.
    opening: Mutex<()>,
    /// The folders its file managers show (`~/…`), followed on each stream opened.
    followed: Mutex<Vec<String>>,
    /// The folders being listed now (`~/…`, one a listing): followed till each is, whatever
    /// the views say meanwhile ([`Listing`]).
    listing: Mutex<Vec<String>>,
    /// Its connection ended and the app is connecting again: said so, not asked.
    reconnecting: AtomicBool,
}

fn hosts() -> &'static Mutex<HashMap<String, Arc<Link>>> {
    static HOSTS: OnceLock<Mutex<HashMap<String, Arc<Link>>>> = OnceLock::new();
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn link(host: &str) -> Result<Arc<Link>, String> {
    hosts().lock().unwrap_or_else(|e| e.into_inner()).get(host).cloned().ok_or_else(|| olo_kit::tr!("This host isn’t connected.").to_owned())
}

/// `host` (its id) is connected through `conn`: what its file managers ask goes there, a
/// stream of the last connection's let go.
pub fn connected(host: &str, conn: Arc<ArmadaConn>) {
    let followed = hosts().lock().unwrap_or_else(|e| e.into_inner()).get(host).map(|l| l.followed.lock().unwrap_or_else(|e| e.into_inner()).clone()).unwrap_or_default();
    let link = Arc::new(Link { conn, session: Mutex::new(None), opening: Mutex::new(()), followed: Mutex::new(followed), listing: Mutex::default(), reconnecting: AtomicBool::new(false) });
    hosts().lock().unwrap_or_else(|e| e.into_inner()).insert(host.to_owned(), link);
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
    }
}

/// The folders `host`'s file managers show now (`~/…`, as their paths have them),
/// followed there: what changes in them is told ([`Told::Changed`]).
pub fn follow(host: &str, dirs: Vec<String>) {
    let Ok(link) = link(host) else { return };
    {
        let mut followed = link.followed.lock().unwrap_or_else(|e| e.into_inner());
        if *followed == dirs {
            return;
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
    fn say_followed(&self, session: &Session) {
        let listing = self.listing.lock().unwrap_or_else(|e| e.into_inner());
        session.follow(&self.wanted(&listing));
    }

    /// The folders shown and those in `listing`, once each.
    fn wanted(&self, listing: &[String]) -> Vec<String> {
        let mut dirs = self.followed.lock().unwrap_or_else(|e| e.into_inner()).clone();
        dirs.extend(listing.iter().cloned());
        dirs.sort();
        dirs.dedup();
        dirs
    }
}

/// A folder being listed on a host's stream, followed there from before its listing is
/// asked till it is back: the host's watch is in place once it has read the ask to follow,
/// before it reads the next. (Followed only once its view showed it, a file made between
/// the listing's read and that word was never shown, 2026-12-09.) A change told while it
/// is listed has its view list it again (`olo_folder_view`'s `dirty`).
struct Listing {
    link: Arc<Link>,
    dir: String,
}

impl Listing {
    fn begin(host: &str, session: &Session, dir: &str) -> Option<Listing> {
        let link = link(host).ok()?;
        {
            let mut listing = link.listing.lock().unwrap_or_else(|e| e.into_inner());
            let followed = link.wanted(&listing).binary_search_by(|d| d.as_str().cmp(dir)).is_ok();
            listing.push(dir.to_owned());
            if !followed {
                session.follow(&link.wanted(&listing));
            }
        }
        Some(Listing { link, dir: dir.to_owned() })
    }
}

impl Drop for Listing {
    /// (Followed on till the views next say what they show: a folder a view shows stays
    /// followed with no gap, and one it doesn't is let go then.)
    fn drop(&mut self) {
        let mut listing = self.link.listing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = listing.iter().position(|d| *d == self.dir) {
            listing.remove(at);
        }
    }
}

/// `host`'s folders stream, opened if it isn't (on the asking worker: never the window's).
fn session(host: &str) -> Result<Arc<Session>, String> {
    let link = link(host)?;
    // (Not over the connection that ended: refused at once, the view saying it connects.)
    if link.reconnecting.load(Ordering::Acquire) {
        return Err(olo_kit::words::tr("Connecting again…").to_owned());
    }
    let _one = link.opening.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = link.session.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|s| !s.shared.ended.load(Ordering::Acquire)) {
        return Ok(session);
    }
    let session = Arc::new(Session::open(host, &link.conn)?);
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
    asks: mpsc::Sender<Ask>,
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
        self.ended.store(true, Ordering::Release);
        for waiter in self.waiting.lock().unwrap_or_else(|e| e.into_inner()).values() {
            waiter.end();
        }
    }
}

impl Session {
    fn open(host: &str, conn: &ArmadaConn) -> Result<Session, String> {
        let stream = conn.open_folders()?;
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
        let (asks, to_write) = mpsc::channel::<Ask>();
        let mut out = stream.try_clone().map_err(|e| e.to_string())?;
        std::thread::Builder::new()
            .name("armada-folders-out".into())
            .spawn(move || {
                for ask in to_write {
                    let Ok(mut line) = serde_json::to_vec(&ask) else { continue };
                    line.push(b'\n');
                    if out.write_all(&line).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let (read_shared, host) = (shared.clone(), host.to_owned());
        std::thread::Builder::new()
            .name("armada-folders-in".into())
            .spawn(move || {
                loop {
                    match read_said(&mut from) {
                        Ok(Some(said)) => heard(&host, &read_shared, said),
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
        let _ = self.asks.send(make(id));
        Ok(Asked { session: self, id, waiter })
    }

    fn follow(&self, dirs: &[String]) {
        let dirs = dirs.iter().filter_map(|d| fo::relative_to_home(d, &self.home)).collect();
        let _ = self.asks.send(Ask::Follow { dirs });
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
                let _ = self.session.asks.send(Ask::Cancel { id: self.id });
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

/// What the stream said, given to what it is for.
fn heard(host: &str, shared: &Shared, said: Said) {
    match said {
        Said::Items { id, .. } | Said::Listed { id, .. } | Said::Info { id, .. } | Said::Refused { id: Some(id), .. } => shared.to(id, said),
        Said::Changed { dir, items, gone, relist } => tell(Told::Changed(Arc::new(changes(host, &dir, items, gone, relist)))),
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
        modified: item.modified_ms.and_then(|ms| u64::try_from(ms).ok()).map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms)),
        mode: item.mode,
        name: item.name,
        app_icon: None,
        downloading: None,
        leads_out: if item.kind == ItemKind::Out { item.link.clone() } else { None },
        launcher: None,
        shown: Default::default(),
    }
}

/// What is at `path` (from home) on `host`'s stream: where it really is (from home), and
/// its item, if anything is there.
fn info(session: &Session, path: String, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<(String, Option<FolderItem>), String> {
    let asked = session.ask(|id| Ask::Stat { id, path })?;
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
    fn listed(rex: &RexPath, hidden: bool, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<ListResult, String> {
        let session = session(&rex.host)?;
        let dir = session.relative(&rex.path)?;
        let _followed = Listing::begin(&rex.host, &session, &rex.path);
        let asked = session.ask(|id| Ask::List { id, dir, hidden })?;
        let mut items = Vec::new();
        loop {
            match asked.next(cancel, wake)? {
                Said::Items { items: page, .. } => items.extend(page),
                Said::Listed { dir, free_bytes, .. } => {
                    let resolved = from_home(&dir);
                    let entries = items.into_iter().map(|item| entry(&rex.host, &resolved, item)).collect();
                    return Ok(ListResult { host: rex.host.clone(), resolved, free_bytes, entries });
                }
                Said::Refused { words, .. } => return Err(olo_kit_base::words::of_said(&words)),
                _ => {}
            }
        }
    }

    fn looked_at(rex: &RexPath, cancel: Option<&AtomicBool>, wake: Option<&CancelWake>) -> Result<StatResult, String> {
        let session = session(&rex.host)?;
        let (path, item) = info(&session, session.relative(&rex.path)?, cancel, wake)?;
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

/// Said where a file manager is asked to change a host's files: it browses them only, for
/// now (ARMADA-HOST-10 stage 3 changes them).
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

    fn mkdir(&self, _: &RexPath, _: bool) -> Result<(RexPath, Option<Entry>), String> {
        Err(not_yet())
    }

    fn rename(&self, _: &RexPath, _: &RexPath, _: bool) -> Result<RexPath, String> {
        Err(not_yet())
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
    let session = session(&rex.host)?;
    // (What it is, from the host, before a byte comes: and where it really is, the copy
    // named from that, never from what was asked, `..` and all.)
    let (path, item) = info(&session, session.relative(&rex.path)?, None, None)?;
    let item = item.ok_or_else(|| olo_kit::tr!("It isn’t there any more.").to_owned())?;
    if item.kind == ItemKind::Out {
        return Err(olo_kit::tr!("Only your home on this host can be shown here.").to_owned());
    }
    if item.mode & 0o111 != 0 || matches!(olo_kit_base::files::kind_for_name(&item.name, false, item.mode), olo_kit_base::files::Kind::Executable | olo_kit_base::files::Kind::Application) {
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
                            let Ok(Ask::Stat { id, path }) = serde_json::from_str::<Ask>(&line) else { continue };
                            let said = match served.iter().find(|s| s.0 == path) {
                                Some(&(_, at, 0, bytes, _)) => Said::Info {
                                    id,
                                    path: at.into(),
                                    item: Some(FolderItem { name: path.clone(), kind: ItemKind::Out, mode: 0o120777, link: Some("/etc/passwd".into()), size: bytes.len() as u64, ..FolderItem::default() }),
                                },
                                Some(&(_, at, mode, bytes, _)) => Said::Info {
                                    id,
                                    path: at.into(),
                                    item: Some(FolderItem { name: at.rsplit('/').next().unwrap().into(), kind: ItemKind::File, mode, size: said_size(at, bytes), ..FolderItem::default() }),
                                },
                                None => Said::Info { id, path, item: None },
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
                ("away", "away", 0, b"", None),
                ("bent.txt", "bent.txt", 0o100644, b"what came", Some("0000000000000000000000000000000000000000000000000000000000000000")),
                ("huge.iso", HUGE, 0o100644, b"", None),
            ],
        );
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let host_id = "open-test";
        connected(host_id, Arc::new(ArmadaConn::LocalUnix { sock_path: sock.clone(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        let open = |path: &str| fetch(&at(host_id, &format!("~/{path}")), &opened);

        let copy = open("notes-link").expect("a file opened");
        assert_eq!(copy, opened.join(host_id).join("docs/notes.txt"), "not named by where the host found it");
        assert_eq!(std::fs::read(&copy).unwrap(), b"hello");
        assert_eq!(std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(copy.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);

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
        assert_eq!(left, ["docs/notes.txt"], "something refused was left in the cache");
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

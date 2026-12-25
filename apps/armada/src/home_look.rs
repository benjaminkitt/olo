//! Quick Look, Get Info and Find on a host's files (#183, #169).
//!
//! Quick Look shows a host's file in the Viewer (`olo_kit::look`) once a copy of it is on
//! this computer: a file of up to [`AUTO_MOST`] is downloaded as soon as it is selected, a
//! larger one when the person asks, if this computer has room for it. Until then, and
//! for what is never downloaded (a folder, a program), a card of the app's own says what
//! it is ([`Card`]). It follows the selection of the view it was opened from, a download
//! given up when another item is chosen. Each copy is in a folder of its own (`0700`, the
//! file `0600`), removed once the Viewer needs it no longer: when it has gone on to the next
//! or has ended, a Save As from it done first ([`Copy`]). A file of this computer's own
//! daemon is here already: the Viewer shows the file itself, of any size, and nothing is
//! copied.
//!
//! Get Info and Find are the folder view's own windows (`olo_folder_view::info`,
//! `olo_folder_view::find`), told what the host says through its stream.

use std::fs::File;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use olo_folder_view::find::{FindMsg, FindWin};
use olo_folder_view::folder::FolderMsg;
use olo_folder_view::info::{InfoMsg, InfoWin};
use olo_folder_view::{Entry, items};
use olo_kit::widgets::{Button, StatusBar, StringView};
use olo_kit::{Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, Messenger, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, canvas, div, px};
use olo_kit_base::files::format_size;
use olo_kit_base::metrics as m;
use olo_kit_base::tracker::{RemoteScheme, RexPath};

use crate::file_manager::Scope;
use crate::file_manager::calls::{self, Fetching};
use crate::{ArmadaApp, Msg};

/// The largest file Quick Look downloads as soon as it is selected (16 MiB).
const AUTO_MOST: u64 = 16 * 1024 * 1024;

/// How long what was up stays while the next file downloads, before the card says so: most
/// are here by then, and no card comes and goes between two of them.
const CARD_AFTER: Duration = Duration::from_millis(300);

/// Items shown, downloads of them, and the cards and Viewers they are shown in: each has a
/// number of its own.
static NEXT: AtomicU64 = AtomicU64::new(1);

fn next() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// What a Quick Look is told.
#[derive(Clone)]
pub(crate) enum Told {
    /// How much of download `.0` has come, of how much.
    Progress(u64, u64, u64),
    /// Download `.0` ended: the copy, or why not.
    Fetched(u64, Result<Arc<Copy>, String>),
    /// The download of item `.0` has gone on for [`CARD_AFTER`].
    Slow(u64),
    /// The arrows of Viewer or card `.0`: the item before or after.
    Step(u64, isize),
    /// Download or Try Again, on the card that says item `.0`.
    Download(u64),
    /// Stop, on the card that says item `.0`.
    Stop(u64),
    /// Viewer `.0` couldn't be started.
    NotStarted(u64),
    /// The card closed (Escape, Space, its close box): card `.0`, where the app didn't
    /// close it itself.
    Close(u64),
    /// Folder `.0`'s items, counted by its host (and whether there were more).
    Counted(u64, (u64, bool)),
}

/// What Quick Look shows of the item.
#[derive(Clone, PartialEq)]
enum State {
    /// Larger than it downloads by itself: asked first.
    Large,
    Fetching {
        got: u64,
        of: u64,
    },
    /// No room for it here.
    NoRoom,
    Failed(String),
    /// A folder or a program: said, never downloaded.
    Described,
    NoViewer,
    /// In the Viewer.
    Shown,
}

/// A Quick Look on a host's item, while it is up.
pub(crate) struct Looking {
    /// The view it follows (a File Manager's, or a host Find window's).
    source: u64,
    /// The File Manager it goes with.
    pane: u64,
    /// The connection its items are of: put away with it.
    scope: Scope,
    label: String,
    entry: Entry,
    /// Which item this is of those it has shown: what a card says is of one.
    generation: u64,
    /// Its download's number, till that ends or is stopped: what another says is of the past.
    attempt: Option<u64>,
    state: State,
    /// Its download has only begun: what was up before stays ([`CARD_AFTER`]).
    waiting: bool,
    /// Its card, while one shows, and the card's number.
    card: Option<(WindowHandle<Card>, u64)>,
    /// Its Viewer, and the Viewer's number.
    look: Option<(olo_kit::look::Look, u64)>,
    fetching: Option<Arc<Fetching>>,
    /// A folder's items, once its host has counted them.
    count: Option<(u64, bool)>,
}

impl Looking {
    /// Whether it shows something, or is about to: a Viewer the person closed ends it.
    fn is_up(&self) -> bool {
        self.card.is_some() || self.fetching.is_some() || self.look.as_ref().is_some_and(|(look, _)| look.is_up())
    }

    /// Its download given up, if one goes on: nothing more is heard of it.
    fn stop(&mut self) {
        self.attempt = None;
        if let Some(f) = self.fetching.take() {
            f.stop();
        }
    }
}

impl Drop for Looking {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A Get Info or Find window of a host's files.
pub(crate) struct HostWindow {
    id: u64,
    /// The File Manager it was opened from.
    pane: u64,
    /// The connection it shows the files of: closed with it.
    scope: Scope,
    window: HostWin,
}

enum HostWin {
    Info(WindowHandle<InfoWin>),
    /// (And the folder it offers beside home.)
    Find(WindowHandle<FindWin>, Option<PathBuf>),
}

impl HostWindow {
    fn close(&self) {
        match &self.window {
            HostWin::Info(window) => window.close(),
            HostWin::Find(window, _) => window.close(),
        }
    }
}

/// The folder Quick Look's copies are in. A run that keeps any holds a lock on it, and so
/// does each Viewer the run opens, which may still be saving from one when the app has
/// ended. Copies left there are cleared by a later run, once nothing holds the lock.
pub(crate) struct Copies {
    folder: PathBuf,
    lock: Mutex<Option<Arc<OwnedFd>>>,
}

impl Copies {
    pub(crate) fn within(folder: PathBuf) -> Arc<Copies> {
        Arc::new(Copies { folder, lock: Mutex::default() })
    }

    fn open(&self) -> std::io::Result<File> {
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&self.folder)
    }

    /// What runs that have ended left, removed. (On a worker.)
    pub(crate) fn clear(&self) {
        let Ok(folder) = self.open() else { return };
        // SAFETY: a descriptor held through the call, which doesn't wait.
        if unsafe { libc::flock(folder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return;
        }
        for left in std::fs::read_dir(&self.folder).into_iter().flatten().flatten() {
            let _ = std::fs::remove_dir_all(left.path());
        }
    }

    /// This run's lock, taken before its first copy. (On a worker.)
    fn lock(&self) -> std::io::Result<Arc<OwnedFd>> {
        let mut lock = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(held) = &*lock {
            return Ok(held.clone());
        }
        self.clear();
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.folder)?;
        let folder = self.open()?;
        // SAFETY: a descriptor held through the call.
        if unsafe { libc::flock(folder.as_raw_fd(), libc::LOCK_SH) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(lock.insert(Arc::new(folder.into())).clone())
    }
}

/// A copy of a host's file, in a folder of its own: removed, folder and all, once nothing
/// has it.
pub(crate) struct Copy {
    file: PathBuf,
    lock: Arc<OwnedFd>,
}

impl Drop for Copy {
    fn drop(&mut self) {
        if let Some(folder) = self.file.parent().map(Path::to_owned) {
            let removing = std::thread::Builder::new().name("armada-look".into()).spawn(move || drop(std::fs::remove_dir_all(folder)));
            if let Err(e) = removing {
                tracing::warn!("Quick Look’s copy stays till the app starts again: {e}");
            }
        }
    }
}

/// The item at `path` of this computer's own daemon, whose home is `home`, as a file here.
fn file_here(home: &Path, path: &Path) -> Option<PathBuf> {
    let path = RexPath::from_remote_path(path)?.path;
    Some(match path.strip_prefix('~') {
        Some("") => home.to_owned(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    })
}

fn host_of(path: &Path) -> Option<String> {
    RexPath::from_remote_path(path).filter(|r| r.scheme == RemoteScheme::Armada).map(|r| r.host)
}

/// What an item is, by the list's own words for its kind and size, and when it was
/// changed: the lines of a card that shows no more of it. (A link's size is its path's.)
fn described(e: &Entry) -> [String; 2] {
    let kind = e.kind_text();
    let what = if e.broken { kind } else { format!("{kind} · {}", format_size(e.size)) };
    [what, modified(e)]
}

fn modified(e: &Entry) -> String {
    if e.modified.is_some() { olo_kit::tr!("Modified {}", olo_kit_base::files::format_time(e.modified)) } else { String::new() }
}

impl ArmadaApp {
    /// The File Manager a view of a host's files belongs to: itself, or the one a Find
    /// window was opened from.
    fn pane_of(&self, view: u64) -> Option<(u64, String)> {
        if let Some(fm) = self.file_managers.iter().find(|f| f.id == view) {
            return Some((fm.id, fm.host.clone()));
        }
        self.host_windows.iter().find(|w| w.id == view).map(|w| (w.pane, w.scope.host.clone()))
    }

    /// Quick Look asked for in a view of a host's files (Space, or its menu): on its
    /// selection, or closed.
    pub(crate) fn host_quick_look(&mut self, source: u64, cx: &mut Cx<Self>) {
        if self.home_look.as_ref().is_some_and(|l| l.source == source && l.is_up()) {
            return self.close_host_look();
        }
        let Some(entry) = olo_folder_view::info_of(source).and_then(|i| i.selected) else { return };
        self.host_look_at(source, entry, cx);
    }

    /// While Quick Look follows view `id`, the item selected there now.
    pub(crate) fn host_look_follows(&mut self, id: u64, cx: &mut Cx<Self>) {
        let Some(l) = self.home_look.as_ref().filter(|l| l.source == id) else { return };
        if !l.is_up() {
            return self.close_host_look();
        }
        match olo_folder_view::info_of(id).and_then(|i| i.selected) {
            Some(e) if e.path != l.entry.path => self.host_look_at(id, e, cx),
            _ => {}
        }
    }

    /// Quick Look on `entry` of view `source`'s.
    pub(crate) fn host_look_at(&mut self, source: u64, entry: Entry, cx: &mut Cx<Self>) {
        let Some((pane, host)) = self.pane_of(source) else { return };
        let Some(scope) = crate::file_manager::scope(&host) else { return self.close_host_look() };
        let label = self.host_name(&host);
        let here = self.config.hosts.iter().any(|h| h.id == host && h.is_local()).then(|| match self.host_home_ref() {
            home if !home.is_empty() && self.connected_host_id.as_deref() == Some(host.as_str()) => PathBuf::from(home),
            _ => olo_folder_view::fs::home(),
        });
        // (A Quick Look of another view's put away; one of this view's goes on.)
        if self.home_look.as_ref().is_some_and(|l| l.source != source || l.scope != scope) {
            self.close_host_look();
        }
        let looking = self.home_look.get_or_insert_with(|| Looking {
            source,
            pane,
            scope: scope.clone(),
            label: label.clone(),
            entry: entry.clone(),
            generation: 0,
            attempt: None,
            state: State::Described,
            waiting: false,
            card: None,
            look: None,
            fetching: None,
            count: None,
        });
        looking.stop();
        looking.entry = entry.clone();
        looking.generation = next();
        let here = here.and_then(|home| file_here(&home, &entry.path));
        // (A link out of home or to nothing has nothing to fetch.)
        looking.state = if entry.is_dir || entry.broken || calls::is_program(&entry.name, entry.kind) {
            State::Described
        } else if !olo_kit::look::Look::available() {
            State::NoViewer
        } else if here.is_some() {
            State::Shown
        } else if entry.size > AUTO_MOST {
            State::Large
        } else {
            State::Fetching { got: 0, of: entry.size }
        };
        looking.waiting = matches!(looking.state, State::Fetching { .. });
        if looking.waiting {
            cx.after(CARD_AFTER, Msg::HomeLook(Told::Slow(looking.generation)));
        }
        looking.count = None;
        if entry.is_dir {
            let (to, generation, path) = (cx.messenger(), looking.generation, entry.path.clone());
            olo_kit::app_kit::pool::run(move || {
                if let Some(items) = calls::details(&scope, &path).ok().and_then(|d| d.items) {
                    to.send(Msg::HomeLook(Told::Counted(generation, items)));
                }
            })
            .detach();
        }
        match here.filter(|_| matches!(looking.state, State::Shown)) {
            // (The person's own file, of this computer's daemon.)
            Some(file) => self.show_in_viewer(&file, None, cx),
            None => {
                if matches!(looking.state, State::Fetching { .. }) {
                    self.start_look_fetch(false, cx);
                }
                self.show_card(cx);
            }
        }
    }

    /// The download started, `asked` for by the person or by itself.
    fn start_look_fetch(&mut self, asked: bool, cx: &mut Cx<Self>) {
        let Some(l) = self.home_look.as_mut() else { return };
        l.stop();
        let (fetching, attempt) = (Fetching::new(), next());
        l.fetching = Some(fetching.clone());
        l.attempt = Some(attempt);
        l.state = State::Fetching { got: 0, of: l.entry.size };
        let (scope, path, copies, to) = (l.scope.clone(), l.entry.path.clone(), self.files.looks.clone(), cx.messenger());
        // (Asked for, a file of any size this computer has room for; by itself, none larger
        // than AUTO_MOST, even one that grew since it was listed.)
        let most = if asked { u64::MAX } else { AUTO_MOST };
        let spawned = std::thread::Builder::new().name("armada-look".into()).spawn(move || {
            let mut told = Instant::now();
            let progress = to.clone();
            let mut tick = |got: u64, of: u64| {
                if told.elapsed().as_millis() >= 100 || got == of {
                    told = Instant::now();
                    progress.send(Msg::HomeLook(Told::Progress(attempt, got, of)));
                }
            };
            let fetched = copies.lock().map_err(|e| e.to_string()).and_then(|lock| {
                let file = calls::fetch_for_look(&scope, &path, &copies.folder, most, &fetching, &mut tick)?;
                Ok(Arc::new(Copy { file, lock }))
            });
            to.send(Msg::HomeLook(Told::Fetched(attempt, fetched)));
        });
        if spawned.is_err() {
            l.stop();
            l.waiting = false;
            l.state = State::Failed(olo_kit::tr!("Couldn’t start the download.").to_owned());
        }
    }

    /// `file` shown in the Viewer: a `copy`, which goes when the Viewer has done with it, or
    /// the person's own file.
    fn show_in_viewer(&mut self, file: &Path, copy: Option<Arc<Copy>>, cx: &mut Cx<Self>) {
        let over = self.exported.clone();
        let Some(l) = self.home_look.as_mut() else { return };
        if let Some((card, _)) = l.card.take() {
            card.close();
        }
        l.state = State::Shown;
        let shown = match l.look.as_ref().filter(|(look, _)| look.is_up()) {
            Some((look, _)) => look.show(file, copy),
            None => {
                let (to, number) = (cx.messenger(), next());
                let lock = copy.as_ref().and_then(|copy| copy.lock.try_clone().ok());
                // (Only to look: a copy goes when the look does, and what was changed in it
                // with it. A file here is shown the same.)
                let look = olo_kit::look::Look::open_copy(file, copy, lock, over.as_deref(), move |said| {
                    to.send(Msg::HomeLook(match said {
                        olo_kit::look::Said::Step(by) => Told::Step(number, by),
                        olo_kit::look::Said::NotStarted => Told::NotStarted(number),
                    }));
                });
                l.look = look.map(|look| (look, number));
                l.look.is_some()
            }
        };
        if !shown {
            l.state = State::NoViewer;
            self.show_card(cx);
        }
    }

    /// Its card, where the Viewer shows nothing of the item: once a download has gone on for
    /// a moment.
    fn show_card(&mut self, cx: &mut Cx<Self>) {
        let reached = self.home_look.as_ref().is_some_and(|l| calls::reached(&l.scope));
        let over = self.exported.clone();
        let to = cx.messenger();
        let Some(l) = self.home_look.as_mut().filter(|l| !l.waiting) else { return };
        l.look = None;
        let card = CardShows::of(l, reached);
        match l.card.as_ref().filter(|(c, _)| c.is_open()) {
            Some((window, _)) => {
                window.messenger().send(CardMsg::Show(card));
            }
            None => {
                let title = l.entry.name.clone();
                let number = next();
                let mut options = WindowOptions::new(title, 400.0, 240.0).min_size(320.0, 200.0).child().dialog();
                // (Where the Viewer opens, which may have had the keyboard till now.)
                if let Some(handle) = over {
                    options = options.foreign_parent(handle);
                }
                let window = olo_kit::open_window(options, move |cx| {
                    let focus = FocusHandle::new();
                    focus.focus(cx);
                    Card { shows: card, to, number, focus }
                });
                l.card = Some((window, number));
            }
        }
    }

    pub(crate) fn home_look_told(&mut self, told: Told, cx: &mut Cx<Self>) {
        // (A copy that comes for no Quick Look, or for an item it has gone on from, goes with
        // the message.)
        let Some(l) = self.home_look.as_mut() else { return };
        match told {
            Told::Progress(attempt, got, of) if l.attempt == Some(attempt) => {
                l.state = State::Fetching { got, of };
                if let Some((card, _)) = l.card.as_ref().filter(|_| !l.waiting) {
                    card.messenger().send(CardMsg::Show(CardShows::of(l, true)));
                }
            }
            Told::Fetched(attempt, fetched) if l.attempt == Some(attempt) => {
                (l.attempt, l.fetching) = (None, None);
                l.waiting = false;
                l.state = match fetched {
                    Ok(copy) => return self.show_in_viewer(&copy.file.clone(), Some(copy), cx),
                    Err(why) if why == calls::NO_ROOM => State::NoRoom,
                    Err(why) if why == calls::LARGER => State::Large,
                    Err(why) => State::Failed(why),
                };
                self.show_card(cx);
            }
            Told::Slow(generation) if generation == l.generation && l.waiting => {
                l.waiting = false;
                self.show_card(cx);
            }
            Told::Counted(generation, items) if generation == l.generation => {
                l.count = Some(items);
                if let Some((card, _)) = l.card.as_ref() {
                    card.messenger().send(CardMsg::Show(CardShows::of(l, true)));
                }
            }
            // (Of what is up now: one put away may still say its last.)
            Told::Step(number, by) if l.look.as_ref().is_some_and(|(_, n)| *n == number) || l.card.as_ref().is_some_and(|(_, n)| *n == number) => {
                let source = l.source;
                if let Some(fm) = self.file_managers.iter().find(|f| f.id == source) {
                    fm.view.send(cx, FolderMsg::Step(by));
                } else if let Some(HostWindow { window: HostWin::Find(w, _), .. }) = self.host_windows.iter().find(|w| w.id == source) {
                    w.messenger().send(FindMsg::Step(by));
                }
            }
            // (Pressed twice, or as the selection went on: once, of the item the card said.)
            Told::Download(generation) if generation == l.generation && matches!(l.state, State::Large | State::Failed(_)) => {
                if calls::reached(&l.scope) {
                    self.start_look_fetch(true, cx);
                    self.show_card(cx);
                }
            }
            Told::NotStarted(number) if l.look.as_ref().is_some_and(|(_, n)| *n == number) && matches!(l.state, State::Shown) => {
                l.state = State::NoViewer;
                self.show_card(cx);
            }
            // (There to download again at once: what the one stopped still says is of the past.)
            Told::Stop(generation) if generation == l.generation && l.fetching.is_some() => {
                l.stop();
                l.waiting = false;
                l.state = State::Large;
                self.show_card(cx);
            }
            Told::Close(number) if l.card.as_ref().is_some_and(|(_, n)| *n == number) => {
                l.card = None;
                self.close_host_look();
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn look_card(&self) -> Option<WindowHandle<Card>> {
        self.home_look.as_ref()?.card.as_ref().map(|(card, _)| card.clone())
    }

    pub(crate) fn close_host_look(&mut self) {
        if let Some(mut l) = self.home_look.take()
            && let Some((card, _)) = l.card.take()
        {
            card.close();
        }
    }

    /// Get Info on a host's items: a window each, told what the host says of it.
    pub(crate) fn open_host_info(&mut self, entries: Vec<Entry>, cx: &mut Cx<Self>) {
        for e in entries {
            let Some(host) = host_of(&e.path) else { continue };
            let Some(scope) = crate::file_manager::scope(&host) else { continue };
            let Some(pane) = self.shown_file_manager().filter(|f| f.host == host).or_else(|| self.file_managers.iter().find(|f| f.host == host)).map(|f| f.id) else { continue };
            let local = self.config.hosts.iter().find(|h| h.id == host).is_some_and(crate::config::HostEntry::is_local);
            let label = self.host_name(&host);
            let id = crate::file_manager::new_view_id(&cx.messenger().map(Msg::FileManager));
            let title = olo_kit::tr!("{} Info", e.name);
            let path = e.path.clone();
            let window = olo_kit::open_window(WindowOptions::new(title, 360.0, 80.0).min_size(300.0, 80.0).fits_content().floating(), move |cx| {
                let info = InfoWin::new(id, e, cx);
                // (This computer's own items say no host.)
                if local { info.on_host(String::new()) } else { info.on_host(label) }
            });
            let to = window.messenger();
            let asked = scope.clone();
            olo_kit::app_kit::pool::run(move || {
                if let Ok(details) = calls::details(&asked, &path) {
                    to.send(InfoMsg::Details(details));
                }
            })
            .detach();
            self.host_windows.push(HostWindow { id, pane, scope, window: HostWin::Info(window) });
        }
    }

    /// Edit ▸ Find… in a File Manager: Find on its host, in its home or the folder it shows.
    pub(crate) fn open_host_find(&mut self, cx: &mut Cx<Self>) {
        let Some(fm) = self.shown_file_manager() else { return };
        let (pane, host) = (fm.id, fm.host.clone());
        let here = fm.view.read(cx).location();
        let name = self.host_in_sentence(&host);
        let Some(scope) = crate::file_manager::scope(&host) else { return self.say(calls::not_connected(name.as_deref()), true, cx) };
        let home = crate::file_manager::home_of(&host);
        let here = (here != home && olo_folder_view::fs::starts_with_dir(&here, &home)).then_some(here);
        // (One that offers the folder shown now, if it is up: raised.)
        if let Some(window) = self.host_windows.iter().filter(|w| w.pane == pane && w.scope == scope).find_map(|w| match &w.window {
            HostWin::Find(window, offered) if *offered == here => Some(window),
            _ => None,
        }) {
            olo_kit::raise(Some(window));
            return;
        }
        let named = here.clone().map(|folder| (fm.name(), folder));
        let id = crate::file_manager::new_view_id(&cx.messenger().map(Msg::FileManager));
        let title = match &name {
            Some(host) => olo_kit::tr!("Find on {}", host),
            None => olo_kit::words::tr("Find").to_owned(),
        };
        let source = Arc::new(calls::HostFind { scope: scope.clone(), name, here: named });
        let window = olo_kit::open_window(WindowOptions::new(title, 680.0, 420.0).min_size(440.0, 260.0), move |cx| FindWin::new(id, source, None, cx));
        self.host_windows.push(HostWindow { id, pane, scope, window: HostWin::Find(window, here) });
    }

    /// Whether `id` is a host window's; its folders followed then are its host's.
    pub(crate) fn host_window_told(&mut self, id: u64, cx: &mut Cx<Self>) -> bool {
        let Some(host) = self.host_windows.iter().find(|w| w.id == id).map(|w| w.scope.host.clone()) else { return false };
        self.follow_host(&host);
        self.host_look_follows(id, cx);
        true
    }

    /// Host window `id` closed.
    pub(crate) fn host_window_closed(&mut self, id: u64) -> bool {
        let Some(at) = self.host_windows.iter().position(|w| w.id == id) else { return false };
        let gone = self.host_windows.remove(at);
        crate::file_manager::forget_view(id);
        if self.home_look.as_ref().is_some_and(|l| l.source == id) {
            self.close_host_look();
        }
        self.follow_host(&gone.scope.host);
        true
    }

    /// File Manager `pane` closed: its host windows, its Quick Look and its copies with it.
    pub(crate) fn close_host_windows_of(&mut self, pane: u64, cx: &mut Cx<Self>) {
        let _ = cx;
        for w in self.host_windows.iter().filter(|w| w.pane == pane) {
            w.close();
        }
        if self.home_look.as_ref().is_some_and(|l| l.pane == pane) {
            self.close_host_look();
        }
    }

    /// `host` is disconnected, or is another computer from now: its host windows and its
    /// Quick Look, which show what the last one has, closed.
    pub(crate) fn close_host_windows_on(&mut self, host: &str) {
        for w in self.host_windows.iter().filter(|w| w.scope.host == host) {
            w.close();
        }
        if self.home_look.as_ref().is_some_and(|l| l.scope.host == host) {
            self.close_host_look();
        }
    }

    /// What changed on a host, told to its host windows.
    pub(crate) fn host_windows_changed(&self, scope: &Scope, changes: &Arc<Vec<olo_folder_view::watch::Change>>) {
        for w in self.host_windows.iter().filter(|w| w.scope == *scope) {
            match &w.window {
                HostWin::Info(window) => {
                    window.messenger().send(InfoMsg::Changed(changes.clone()));
                }
                HostWin::Find(window, _) => {
                    window.messenger().send(FindMsg::Changed(changes.clone()));
                }
            }
        }
    }

    /// The folders `host`'s host windows show, to follow with its File Managers'.
    pub(crate) fn host_windows_watched(&self, host: &str) -> Vec<PathBuf> {
        self.host_windows.iter().filter(|w| w.scope.host == host).flat_map(|w| olo_folder_view::info_of(w.id).map(|i| i.watched).unwrap_or_default()).collect()
    }

    /// A folder of a host's opened from a Find window: shown in the File Manager it was
    /// opened from, the app in front (`select`: the item in it, Show in Folder).
    pub(crate) fn host_window_goes(&mut self, id: u64, folder: PathBuf, select: Option<PathBuf>, cx: &mut Cx<Self>) -> bool {
        let Some(pane) = self.host_windows.iter().find(|w| w.id == id).map(|w| w.pane) else { return false };
        let Some(fm) = self.file_managers.iter().find(|f| f.id == pane) else { return true };
        fm.view.update(cx, |v, cx| {
            if v.location() == folder {
                v.select_paths(&select.into_iter().collect::<Vec<_>>());
                cx.invalidate();
            } else {
                v.go_to(folder, select, cx);
            }
        });
        self.show_file_manager(pane, cx);
        cx.activate_window();
        true
    }

    /// The handle the app's window is exported as, for the Viewer to open over it: asked
    /// once, the first time a File Manager shows.
    pub(crate) fn export_for_look(&mut self, cx: &mut Cx<Self>) {
        if self.export_asked {
            return;
        }
        self.export_asked = true;
        let to = cx.messenger();
        cx.export_handle(move |handle| {
            to.send(Msg::Exported(handle));
        });
    }
}

/// What the card says.
#[derive(Clone)]
pub(crate) struct CardShows {
    /// The item it says ([`Looking::generation`]), which its buttons are of.
    of: u64,
    icon: String,
    name: String,
    /// Under the name: what it is, and where.
    lines: Vec<String>,
    /// In error ink, above the lines (a download that failed).
    error: Option<String>,
    /// A download's bar: its figures.
    bar: Option<(f32, String)>,
    /// Download or Try Again (and whether it can be pressed).
    action: Option<(&'static str, bool)>,
    /// A small Stop beside the bar.
    stop: bool,
}

impl CardShows {
    fn of(l: &Looking, reached: bool) -> CardShows {
        let e = &l.entry;
        let mut shows = CardShows { of: l.generation, icon: items::icon_of(e).to_owned(), name: e.name.clone(), lines: Vec::new(), error: None, bar: None, action: None, stop: false };
        let size = format_size(e.size);
        match &l.state {
            State::Described if e.is_dir => {
                let what = match l.count {
                    Some((n, false)) => olo_kit_base::words::grouped_count(n, "Folder · 1 item", "Folder · {n} items"),
                    Some((n, true)) => olo_kit::tr!("Folder · more than {} items", olo_kit::style::thousands(usize::try_from(n).unwrap_or(usize::MAX))),
                    None => olo_kit::tr!("Folder").to_owned(),
                };
                shows.lines = vec![what, modified(e)];
            }
            State::Described => shows.lines = described(e).to_vec(),
            State::Large => {
                shows.lines = vec![olo_kit::tr!("{} on {}", size, l.label), olo_kit::tr!("Quick Look downloads the file to this computer first.").to_owned()];
                shows.action = Some(("Download", reached));
            }
            State::Fetching { got, of } => {
                shows.lines = vec![olo_kit::tr!("Downloading from {}…", l.label)];
                let fraction = if *of > 0 { *got as f32 / *of as f32 } else { 0.0 };
                shows.bar = Some((fraction, olo_kit::tr!("{} of {}", format_size(*got), format_size(*of))));
                shows.stop = true;
            }
            State::NoRoom => {
                shows.lines = vec![olo_kit::tr!("{} on {}", size, l.label)];
                shows.error = Some(olo_kit::tr!("Not enough room on this computer to download it.").to_owned());
            }
            State::Failed(why) => {
                shows.error = Some(olo_kit::tr!("Couldn’t download “{}”", e.name));
                shows.lines = vec![why.clone()];
                shows.action = Some(("Try Again", reached));
            }
            State::NoViewer => {
                shows.lines = described(e).to_vec();
                shows.lines.push(olo_kit::tr!("Olo Viewer isn’t on this computer.").to_owned());
            }
            State::Shown => {}
        }
        shows.lines.retain(|l| !l.is_empty());
        shows
    }
}

/// Quick Look's card: what it is, why it isn't shown yet, and what can be done.
pub(crate) struct Card {
    shows: CardShows,
    to: Messenger<Msg>,
    number: u64,
    /// Its keys': the arrows, Space, Escape.
    focus: FocusHandle,
}

/// What a card is told, or its buttons say.
#[derive(Clone)]
pub(crate) enum CardMsg {
    Show(CardShows),
    /// Its button, pressed as it said item `.0`.
    Download(u64),
    Stop(u64),
}

impl Card {
    fn key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        let step = match k.key.as_str() {
            "up" | "left" => Some(-1),
            "down" | "right" => Some(1),
            _ => None,
        };
        if let Some(by) = step.filter(|_| !k.modifiers.modified()) {
            self.to.send(Msg::HomeLook(Told::Step(self.number, by)));
        } else if k.key == "escape" || k.key == "space" || (k.key == "y" && k.modifiers.platform) {
            cx.close_window();
        } else if k.key == "enter"
            && let Some((_, true)) = self.shows.action
        {
            self.to.send(Msg::HomeLook(Told::Download(self.shows.of)));
        } else {
            return;
        }
        cx.stop_propagation();
    }
}

impl View for Card {
    type Message = CardMsg;

    fn message(&mut self, message: CardMsg, cx: &mut Cx<Self>) {
        match message {
            CardMsg::Show(shows) => {
                if self.shows.name != shows.name {
                    cx.set_window_title(shows.name.clone());
                }
                self.shows = shows;
                cx.invalidate();
            }
            CardMsg::Download(of) => {
                self.to.send(Msg::HomeLook(Told::Download(of)));
            }
            CardMsg::Stop(of) => {
                self.to.send(Msg::HomeLook(Told::Stop(of)));
            }
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.to.send(Msg::HomeLook(Told::Close(self.number)));
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.focus.focus_if_none(cx);
        let s = &self.shows;
        let p = olo_kit::theme::palette();
        let icon = s.icon.clone();
        let key = olo_kit::style::key(("look-card-icon", &icon));
        let mut words = div().flex().flex_col().items_center().text_center().gap(px(m::TIGHT)).w_full().max_w(px(340.0));
        words = words.child(
            canvas(move |g, b| {
                olo_kit::icons::paint(g, b, &icon);
            })
            .paint_key(key)
            .w(px(48.0))
            .h(px(48.0))
            .mb(px(4.0)),
        );
        words = words.child(StringView::new(s.name.clone()).bold(true).centred(true).cut(true).name(true));
        if let Some(error) = &s.error {
            words = words.child(StringView::new(error.clone()).wrap(true).color(olo_kit::style::c(olo_theme::readable(p.failure, p.panel_background, 4.5))));
        }
        for line in &s.lines {
            words = words.child(StringView::new(line.clone()).wrap(true).dim(true));
        }
        if let Some((fraction, figures)) = &s.bar {
            let stop = Button::new("Stop").small().beside(olo_kit::style::PLAIN_SIZE).on_click(cx.msg(CardMsg::Stop(s.of)));
            let bar = StatusBar::new(*fraction).trailing(figures.clone()).bar_height(8.0).color(olo_kit::style::neutral_bar(&p));
            let under_bar = (olo_kit::widgets::SMALL_BUTTON_HEIGHT - 8.0) / 2.0;
            words = words.child(
                div()
                    .mt(px(m::SPACING))
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap(px(m::SPACING))
                    .child(div().flex_1().min_w_0().pb(px(under_bar)).child(bar))
                    .child(div().flex_shrink_0().child(stop)),
            );
        }
        if let Some((label, enabled)) = s.action {
            let button = Button::new(label).default(true).enabled(enabled).on_click(cx.msg(CardMsg::Download(s.of)));
            words = words.child(div().mt(px(m::SPACING)).child(button));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(px(m::WINDOW_INSET))
            .bg(olo_kit::style::c(p.panel_background))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Card::key))
            .child(words)
            .into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home_ops::tests::{HANG_GUARD, Host, file_manager, holds};
    use crate::projects::test_host::ask;
    use crate::test_dir::TestDir;
    use std::io::BufRead as _;
    use std::os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _};
    use std::sync::atomic::AtomicUsize;

    /// A file too large to be fetched unasked is fetched once, though Return is pressed twice
    /// on its card, and its copy is there as long as the Viewer needs it: a Save As under way
    /// as Quick Look is put away goes through, and then the copy is gone. (Faults: each press
    /// fetched it; the Viewer was killed as it saved, or its copy went under it.)
    #[test]
    fn a_large_file_is_fetched_once_and_stays_till_the_viewer_has_saved_it() {
        const RUN: &str = "OLO_TEST_LOOK";
        let run = TestDir::new("look-saved-run");
        // (A stand-in for the Viewer: it says the file it is shown, then that it was put
        // away, and saves the file once the test lets it.)
        let alone = crate::projects::test_host::alone_with("en", "home_look::tests::a_large_file_is_fetched_once_and_stays_till_the_viewer_has_saved_it", |child| {
            let viewer = run.join("olo-viewer");
            std::fs::write(&viewer, format!("#!/bin/sh\nshift $(($# - 1))\ncd \"${RUN}\"\necho \"$1\" > says\nwhile read -r _; do :; done\necho closing > says\nread -r _ < go\ncp \"$1\" saved\n"))
                .unwrap();
            std::fs::set_permissions(&viewer, std::fs::Permissions::from_mode(0o755)).unwrap();
            for name in ["says", "go"] {
                let name = std::ffi::CString::new(run.join(name).as_os_str().as_bytes()).unwrap();
                // SAFETY: a path ending in NUL, in this test's own folder.
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            }
            let path = std::env::var_os("PATH").unwrap_or_default();
            child.env(RUN, &*run).env("PATH", std::env::join_paths(std::iter::once(run.to_path_buf()).chain(std::env::split_paths(&path))).unwrap());
        });
        if !alone {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let run = PathBuf::from(std::env::var_os(RUN).unwrap());
        let (told, viewer) = std::sync::mpsc::channel();
        // (Open to write too, so the pipe doesn't end as each writer does.)
        let says = std::fs::OpenOptions::new().read(true).write(true).open(run.join("says")).unwrap();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(says).lines().map_while(Result::ok) {
                let _ = told.send(line);
            }
        });
        let dir = TestDir::new("look-saved");
        let gets = Arc::new(AtomicUsize::new(0));
        let asked = gets.clone();
        let host = Host::start(
            &dir,
            Arc::new(move |from_app, bytes| {
                asked.fetch_add(usize::from(from_app && holds(bytes, "home_get")), Ordering::Relaxed);
                true
            }),
        );
        File::create(host.home.join("film.mkv")).unwrap().set_len(AUTO_MOST + 1).unwrap();
        let (window, win) = file_manager("look-saved", &host, "film.mkv");
        ask(&window, move |app, cx| {
            // (Another computer's: this one's own files are here already.)
            app.config.hosts[0].address = "sam@build-box".into();
            app.shown_file_manager().unwrap().view.update(cx, |view, cx| {
                let film = view.location().join("film.mkv");
                view.select_paths(&[film]);
                cx.invalidate();
            });
            cx.after_flush(move |cx| {
                cx.update_main_view(|app: &mut ArmadaApp, cx| app.host_quick_look(win, cx));
            });
        });
        olo_kit::lint::until_drawn(&window, "the file’s card", |app, _| app.look_card().is_some());
        let card = ask(&window, |app, _| app.look_card()).unwrap();
        // (Drawn first: a card has the keyboard from its first frame on.)
        for key in olo_kit::lint::drawn(&card, |cx| [cx.headless_key("enter"), cx.headless_key("enter")]) {
            key.recv_timeout(HANG_GUARD).expect("the display thread takes the key");
        }
        let copy = PathBuf::from(viewer.recv_timeout(HANG_GUARD).expect("the Viewer never showed it"));
        ask(&window, |app, _| app.close_host_look());
        assert_eq!(viewer.recv_timeout(HANG_GUARD).as_deref(), Ok("closing"));
        assert!(copy.exists(), "its copy went as the Viewer was saving it");
        std::fs::write(run.join("go"), "go\n").unwrap();
        let until = std::time::Instant::now() + HANG_GUARD;
        while copy.parent().unwrap().exists() {
            assert!(std::time::Instant::now() < until, "its copy stayed though the Viewer has ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        window.close();
        assert_eq!((std::fs::metadata(run.join("saved")).map(|m| m.len()).ok(), gets.load(Ordering::Relaxed)), (Some(AUTO_MOST + 1), 1), "what was saved, and how often it was fetched");
    }
}

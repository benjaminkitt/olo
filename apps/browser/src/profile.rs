//! A profile owns its Hub. Window loopers can move tabs between one
//! another without giving a page access to another profile's process.

use crate::{
    Msg,
    downloads::{Seen, Transfers},
    next_id, preferences,
    session::{Library, Store, Writers},
};
use olo_browser::profiles::Folder;
use olo_browser_engine::{Action, Change, Command, Engine, Event, Frame, Identity, Launch, PageTheme, Viewport};
use olo_kit::{ExternalBuffer, ExternalFrame, ExternalMemory, ExternalPlane, Messenger, settings::light_sites};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

// A test puts a stand-in for the engine here.
struct Running<E = Engine> {
    generation: u64,
    engine: E,
    theme: PageTheme,
}

#[derive(Default)]
struct Routes {
    library: Arc<Library>,
    windows: HashMap<u64, Messenger<Msg>>,
    leaving: HashSet<u64>,
    players: HashMap<u64, Messenger<Msg>>,
    active: Option<u64>,
}

pub struct Profile {
    pub folder: Arc<Folder>,
    directory: PathBuf,
    pub number: u64,
    pub watch: Arc<crate::watchdog::Watch>,
    pub private: bool,
    pub light_sites: Arc<light_sites::List>,
    pub store: Option<Store>,
    pub recent: crate::passwords::Recent,
    pub hub: AtomicU32,
    pub gpu: AtomicBool,
    pub high_resolution: AtomicBool,
    pub agent: bool,
    #[cfg(any(debug_assertions, feature = "development"))]
    pub trace: crate::trace::Trace,
    pub transfers: Transfers,
    engine: Mutex<Option<Running>>,
    routes: Arc<Mutex<Routes>>,
}

// A profile's windows, its engine run and that run's downloads change
// together. Their locks are taken in this order: `routes`, then
// `engine`, then the downloads' own. A run begins and ends under
// `engine`, and its downloads are emptied there as it ends. No message
// goes to a window while `engine` or the downloads' lock is held.

/// Adds `window` to its profile. Returns the library and the downloads
/// as they are now. The last window's close empties the downloads under
/// the same lock, so a window that comes as that one goes starts with
/// none of them.
fn enter(routes: &Mutex<Routes>, transfers: &Transfers, window: u64, target: Messenger<Msg>) -> (Arc<Library>, Seen) {
    let mut routes = routes.lock().unwrap();
    routes.windows.insert(window, target);
    routes.active = Some(window);
    (routes.library.clone(), transfers.seen())
}

/// Takes `window` away from its profile. The profile's last window
/// takes the engine run with it: the run leaves `engine` and its
/// downloads leave the list and the badge before another window can
/// register. A window that registered first keeps the run. Returns the
/// run that ended, for the caller to drop once the locks are free.
fn leave<E>(routes: &Mutex<Routes>, engine: &Mutex<Option<Running<E>>>, transfers: &Transfers, hub: &AtomicU32, window: u64) -> Option<Running<E>> {
    let mut routes = routes.lock().unwrap();
    routes.windows.remove(&window);
    routes.leaving.remove(&window);
    if routes.active == Some(window) {
        routes.active = routes.windows.keys().next().copied();
    }
    if !routes.windows.is_empty() {
        return None;
    }
    let mut running = engine.lock().unwrap();
    let ended = running.take();
    transfers.end();
    hub.store(0, Ordering::Release);
    ended
}

pub struct Presentation {
    pub viewport: Viewport,
    pub frame: ExternalFrame,
    #[cfg(any(debug_assertions, feature = "development"))]
    pub ticket: Option<crate::trace::Ticket>,
}

static INSTALLED: OnceLock<PathBuf> = OnceLock::new();

/// Hold the version directory even before the first tab needs a worker.
/// Each worker also takes its own lock and verifies all signed files.
pub fn pin_engine() -> Option<File> {
    let root = olo_browser_engine::package::bundled_version().ok()??;
    let directory = INSTALLED.get_or_init(|| root);
    let reader = File::open(directory).ok()?;
    reader.try_lock_shared().ok()?;
    Some(reader)
}

pub fn engine_directory() -> io::Result<PathBuf> {
    if let Some(installed) = INSTALLED.get() {
        return Ok(installed.clone());
    }
    // A release never falls back to another installation if its receipt
    // is unavailable. About can retry after Setup finishes copying it.
    if let Some(root) = olo_browser_engine::package::bundled_version()? {
        return Ok(root);
    }
    Ok(std::env::var_os("OLO_BROWSER_ENGINE").map(PathBuf::from).unwrap_or_else(|| olo_xdg::data_dir().join("Browser/Engine/Current")))
}

impl Profile {
    pub fn new(private: bool, folder: Arc<Folder>, writers: &mut Writers, watch: Arc<crate::watchdog::Watch>, reports: Arc<crate::downloads::Reports>) -> Arc<Self> {
        let number = next_id();
        let agent = folder.screen.is_some();
        let routes = Arc::new(Mutex::new(Routes::default()));
        let store = (!private).then(|| {
            let routes = routes.clone();
            writers.open(folder.clone(), move |library| {
                let mut routes = routes.lock().unwrap();
                let update = library.map(Arc::new);
                if let Some(library) = &update {
                    routes.library = library.clone();
                }
                for window in routes.windows.values() {
                    window.send(Msg::Library(update.clone()));
                }
            })
        });
        // A pending site edit can outlive its last window.
        let editing = folder.clone();
        let keeps = match (private, folder.may_be_linked()) {
            (true, _) => light_sites::Keeps::Private,
            (false, true) => light_sites::Keeps::Desktop,
            (false, false) => light_sites::Keeps::Profile,
        };
        let light_sites = light_sites::List::open(&folder.root, keeps, move |first| {
            let _lease = &editing;
            crate::app(crate::AppEvent::Theme(Some(number), first));
        });
        Arc::new(Self {
            number,
            light_sites,
            watch,
            private,
            agent,
            #[cfg(any(debug_assertions, feature = "development"))]
            trace: crate::trace::Trace::open(private, agent),
            directory: if private { olo_xdg::runtime_dir() } else { folder.root.join("Profile") },
            folder,
            store,
            recent: Default::default(),
            transfers: Transfers::new(number, reports),
            hub: AtomicU32::new(0),
            gpu: AtomicBool::new(false),
            high_resolution: AtomicBool::new(false),
            engine: Mutex::default(),
            routes,
        })
    }

    pub fn register(&self, window: u64, target: Messenger<Msg>) -> (Arc<Library>, Seen) {
        enter(&self.routes, &self.transfers, window, target)
    }

    pub fn register_player(&self, window: u64, target: Messenger<Msg>) {
        self.routes.lock().unwrap().players.insert(window, target);
    }

    pub fn unregister_player(&self, window: u64) {
        self.routes.lock().unwrap().players.remove(&window);
    }

    pub fn pending_downloads(&self) -> Vec<u64> {
        self.transfers.snapshot().values().filter(|item| item.status <= 1).map(|item| item.download).collect()
    }

    // Two window loopers can finish their page checks together. Count a
    // window as gone as soon as it agrees to leave. Only the last one
    // can stop the profile's downloads, and only those shown at approval.
    pub fn finish_window(&self, window: u64, approved: &[u64]) -> Result<(), Vec<u64>> {
        let mut routes = self.routes.lock().unwrap();
        let last = routes.windows.keys().all(|id| *id == window || routes.leaving.contains(id));
        let pending = if last { self.pending_downloads() } else { Vec::new() };
        if pending.iter().any(|id| approved.binary_search(id).is_err()) {
            return Err(pending);
        }
        routes.leaving.insert(window);
        drop(routes);
        for download in pending {
            let _ = self.send(None, 0, next_id(), Action::Cancel { download });
        }
        Ok(())
    }

    pub fn unregister(&self, window: u64) {
        drop(leave(&self.routes, &self.engine, &self.transfers, &self.hub, window));
    }

    pub fn activate(&self, window: u64) {
        self.routes.lock().unwrap().active = Some(window);
    }

    pub fn update_theme(&self, first: bool) {
        self.broadcast(|| Msg::Theme(first));
        let mut running = self.engine.lock().unwrap();
        let Some(running) = running.as_mut() else { return };
        let theme = preferences::page_theme(self.light_sites.hosts().unwrap_or_default());
        if running.theme != theme && running.engine.send(Command { id: None, view: 0, request: next_id(), action: Action::Theme(theme.clone()) }).is_ok() {
            running.theme = theme;
        }
    }

    pub fn start(self: &Arc<Self>, check: Option<olo_browser_engine::Verification>) -> io::Result<()> {
        let mut running = self.engine.lock().unwrap();
        if running.is_some() {
            return Ok(());
        }
        let root = engine_directory()?;
        let profile = self.directory.clone();
        let theme = preferences::page_theme(self.light_sites.hosts().unwrap_or_default());
        let modifiers = olo_kit::external_modifiers(u32::from_le_bytes(*b"XR24"));
        let options = Launch {
            root,
            profile,
            memory_limit_mib: 0,
            private: self.private,
            agent: self.agent,
            spelling: !self.private && !self.agent,
            dark: theme.dark,
            language: olo_kit::words::current().code.to_owned(),
            modifiers: modifiers.clone(),
        };
        let generation = next_id();
        let mut receiver = Receiver {
            _folder: self.folder.clone(),
            locations: Default::default(),
            notices: Default::default(),
            spelling: Default::default(),
            owner: Arc::downgrade(self),
            generation,
            buffers: HashMap::new(),
            members: Vec::new(),
            modifiers,
        };
        let watch = self.watch.clone();
        let engine = Engine::start(options, check, move |pid| watch.attach(pid), move |event| receiver.receive(event))?;
        // The first window to start the Hub queues its theme before any
        // window can open a view, even while verification is in progress.
        engine.send(Command { id: None, view: 0, request: next_id(), action: Action::Theme(theme.clone()) })?;
        // The receiver waits for this lock, so the list takes this run's updates from the
        // first one on.
        self.transfers.begin(generation);
        *running = Some(Running { generation, engine, theme });
        Ok(())
    }

    pub fn send(&self, id: Option<Identity>, view: u64, request: u64, action: Action) -> io::Result<()> {
        if id.is_some_and(|i| i.profile != self.number) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let engine = self.engine.lock().unwrap();
        engine.as_ref().ok_or(io::ErrorKind::NotConnected)?.engine.send(Command { id, view, request, action })
    }

    pub fn reply(&self, generation: u64, action: Action) {
        let running = self.engine.lock().unwrap();
        if let Some(running) = running.as_ref().filter(|r| r.generation == generation) {
            let _ = running.engine.send(Command { id: None, view: 0, request: next_id(), action });
        }
    }

    pub fn high_resolution(&self, active: bool) {
        if self.high_resolution.swap(active, Ordering::AcqRel) != active {
            self.broadcast(|| Msg::VideoBudget);
        }
    }

    fn broadcast(&self, msg: impl Fn() -> Msg) {
        let routes = self.routes.lock().unwrap();
        for target in routes.windows.values().chain(routes.players.values()) {
            target.send(msg());
        }
    }
}

struct Receiver {
    // Keep the profile in use while the engine finishes writing.
    _folder: Arc<Folder>,
    locations: crate::location::Locations,
    notices: crate::notices::Notices,
    spelling: crate::spelling::Spelling,
    owner: Weak<Profile>,
    generation: u64,
    members: Vec<olo_browser_engine::Member>,
    modifiers: Vec<u64>,
    buffers: HashMap<(u64, i32), u64>,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.video(crate::media::Event::Disconnected);
    }
}

impl Receiver {
    fn video(&self, event: crate::media::Event) -> bool {
        crate::app(crate::AppEvent::Video(self.owner.clone(), self.generation, event));
        true
    }

    fn receive(&mut self, event: Event) -> bool {
        let Some(owner) = self.owner.upgrade() else { return false };
        {
            let mut running = owner.engine.lock().unwrap();
            if running.as_ref().is_none_or(|r| r.generation != self.generation) {
                return false;
            }
            if let Change::Lost(error) = event.change {
                // The run ends under the lock that begins the next one, and its downloads
                // go with it.
                let ended = running.take();
                owner.transfers.end();
                owner.hub.store(0, Ordering::Release);
                drop(running);
                drop(ended);
                owner.broadcast(|| Msg::DownloadsChanged(true));
                owner.broadcast(|| Msg::Lost(error.clone()));
                return false;
            }
            if let Change::Ready { hub, gpu } = event.change {
                // Kept under the lock, so an ended run's late word cannot follow the next
                // run's.
                owner.hub.store(hub, Ordering::Release);
                owner.gpu.store(gpu, Ordering::Release);
                drop(running);
                owner.broadcast(|| Msg::Ready);
                return true;
            }
        }
        let Event { id, view, change } = event;
        let change = match change {
            Change::GeolocationRequestPosition { item_id } | Change::GeolocationStartWatching { item_id } => {
                self.locations.start(&owner, self.generation, item_id, matches!(change, Change::GeolocationStartWatching { .. }));
                return true;
            }
            Change::GeolocationCancelPositionRequest { item_id } | Change::GeolocationStopWatching { item_id } => {
                self.locations.cancel(item_id);
                return true;
            }
            Change::NotificationShow { notification, replaces, origin, title, body, sticky } => {
                self.notices.submit(&owner, self.generation, crate::notices::Request::Show { id: notification, replaces, origin, title, body, sticky });
                return true;
            }
            Change::NotificationClose { item_id } => {
                self.notices.submit(&owner, self.generation, crate::notices::Request::Close(item_id));
                return true;
            }
            Change::SpellCheckerCheck { request_id, text } => return self.spelling.submit(self.owner.clone(), self.generation, crate::spelling::Query::Check { ticket: request_id, text }),
            Change::SpellCheckerGuesses { request_id, word } => return self.spelling.submit(self.owner.clone(), self.generation, crate::spelling::Query::Guesses { ticket: request_id, word }),
            Change::AppVideoDemand { server, sink, priority, large } => return self.video(crate::media::Event::Demand { server, sink, priority, large }),
            Change::AppVideoRetired { server, sink, token } => return self.video(crate::media::Event::Retired { server, sink, token }),
            Change::AppMediaClosed { server } => return self.video(crate::media::Event::Closed { server }),
            Change::AppMemoryActivity => {
                owner.watch.activity();
                return true;
            }
            Change::Processes { members, more } => {
                if self.members.len() + members.len() > 65536 {
                    return false;
                }
                self.members.extend(members);
                if !more {
                    owner.watch.processes(owner.number, std::mem::take(&mut self.members));
                }
                return true;
            }
            Change::Checking(percent) => {
                owner.broadcast(|| Msg::Checking(percent));
                return true;
            }
            Change::Download(download) => {
                // The window that closes last can end this run between the check above and
                // here. The list then refuses the update, and no window is told of it.
                if let Some(changed) = owner.transfers.update(self.generation, download, !owner.private && !owner.agent) {
                    owner.broadcast(|| Msg::DownloadsChanged(changed));
                }
                return true;
            }
            other => other,
        };
        let route = {
            let routes = owner.routes.lock().unwrap();
            let window = match id {
                Some(id) if id.profile == owner.number => Some(id.window),
                Some(_) => return false,
                None => routes.active,
            };
            window.and_then(|w| routes.windows.get(&w).or_else(|| routes.players.get(&w))).cloned()
        };
        let Some(route) = route else {
            if let Change::PipOpen { player, .. } = change {
                let _ = owner.send(id, player, next_id(), Action::PipEnd { keep_playing: true });
            }
            if let Change::Related { token, .. } = change {
                let _ = owner.send(None, 0, next_id(), Action::ForgetRelated { token });
            }
            return true;
        };
        if let Change::ViewInspectorEvent { session, space, serial, channel, resource, payload } = change {
            if let Some(id) = id.filter(|_| !owner.private && !owner.agent) {
                let event = crate::inspector::Event::read((space, serial), &channel, resource, payload);
                route.send(Msg::Inspect(id, session, Box::new(event)));
            }
            return true;
        }
        if let Change::ViewDocumentReply { request, space, serial, frame_space, frame_serial, parent_space, parent_serial, accepted, result } = change {
            if let Some(id) = id {
                let part = crate::semantics::Part::read(request, (space, serial), (frame_space, frame_serial), (parent_space, parent_serial), accepted, result);
                route.send(Msg::DocumentReply(id, Box::new(part)));
            }
            return true;
        }
        if let (Some(id), Change::Frame(frame)) = (id, &change) {
            let memory = if frame.fourcc.is_some() { ExternalMemory::DmaBuf } else { ExternalMemory::Bitmap };
            let Change::Frame(frame) = change else { unreachable!() };
            let viewport = Viewport { width: frame.width, height: frame.height, scale: frame.scale };
            match self.frame(frame, memory, id, view, route.clone()) {
                Ok(frame) => {
                    route.send(Msg::Present(id, view, frame));
                }
                Err(_) => {
                    route.send(Msg::Rejected(id, view, memory, viewport));
                }
            }
        } else {
            route.send(Msg::Event(Box::new(Event { id, view, change })));
        }
        true
    }

    fn frame(&mut self, mut frame: Frame, memory: ExternalMemory, id: Identity, view: u64, route: Messenger<Msg>) -> io::Result<Presentation> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let viewport = Viewport { width: frame.width, height: frame.height, scale: frame.scale };
        if !(0.25..=8.).contains(&frame.scale) || frame.page == 0 || frame.installation == 0 {
            return Err(invalid());
        }
        let (fourcc, modifier) = match memory {
            ExternalMemory::Bitmap if frame.bgra == Some(true) => (u32::from_le_bytes(*b"XR24"), 0),
            ExternalMemory::DmaBuf => {
                let format = frame.fourcc.ok_or_else(invalid)?.to_le_bytes();
                let modifier = frame.modifier.ok_or_else(invalid)?;
                if !matches!(&format, b"XR24" | b"AR24") || !self.modifiers.contains(&modifier) {
                    return Err(invalid());
                }
                (u32::from_le_bytes(*b"XR24"), modifier)
            }
            _ => return Err(invalid()),
        };
        if self.buffers.len() >= 256 {
            self.buffers.retain(|(installation, _), _| *installation == frame.installation);
        }
        let key = *self.buffers.entry((frame.installation, frame.bitmap)).or_insert_with(next_id);
        #[cfg(any(debug_assertions, feature = "development"))]
        let ticket = self.owner.upgrade().and_then(|owner| owner.trace.frame(key, &frame));
        let planes = frame.planes.into_iter().zip(frame.files).map(|(plane, file)| ExternalPlane { fd: Arc::new(file), offset: plane.offset, stride: plane.stride }).collect();
        let credit = Mutex::new(frame.credit.take());
        let buffer = ExternalBuffer {
            id: key,
            width: frame.storage_width,
            height: frame.storage_height,
            fourcc,
            modifier,
            planes,
            released: Arc::new(move |_| {
                #[cfg(any(debug_assertions, feature = "development"))]
                if let Some(ticket) = ticket {
                    ticket.mark("released");
                }
                credit.lock().unwrap().take();
            }),
        };
        let reject = Arc::new(move |_| {
            #[cfg(any(debug_assertions, feature = "development"))]
            if let Some(ticket) = ticket {
                ticket.mark("rejected");
            }
            route.send(Msg::Rejected(id, view, memory, viewport));
        });
        let frame = ExternalFrame::checked(buffer, memory, [frame.width, frame.height], frame.damage, reject)?;
        #[cfg(any(debug_assertions, feature = "development"))]
        let frame = match ticket {
            Some(ticket) => frame.on_submit(move |_| ticket.mark("submitted")).on_presentation(move |outcome| ticket.presentation(outcome)),
            None => frame,
        };
        Ok(Presentation {
            viewport,
            frame,
            #[cfg(any(debug_assertions, feature = "development"))]
            ticket,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads::{Reports, under_way};
    use std::{sync::mpsc, time::Duration};

    // Ends a broken test. Nothing here is timed.
    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// Stands in for an engine. Its end tells the test and then waits to be let go.
    struct Held {
        ending: mpsc::Sender<()>,
        go: mpsc::Receiver<()>,
    }

    impl Drop for Held {
        fn drop(&mut self) {
            let _ = self.ending.send(());
            let _ = self.go.recv_timeout(HANG_GUARD);
        }
    }

    fn run(generation: u64, engine: Option<Held>) -> Option<Running<Option<Held>>> {
        Some(Running { generation, engine, theme: PageTheme { dark: false, force_dark: false, exceptions: Arc::default() } })
    }

    /// The profile's last window closes on its looper while another window opens on its own.
    #[test]
    fn a_window_that_comes_as_the_last_one_goes_starts_with_no_downloads_and_keeps_its_engine() {
        let looper = olo_kit::app_kit::Looper::new("windows");
        let window = || Messenger::new(looper.handle(), |_, _: Msg| {});
        let routes = Mutex::new(Routes::default());
        let engine = Mutex::new(None);
        let (reports, badge) = Reports::held();
        let transfers = Transfers::new(1, reports);
        let hub = AtomicU32::new(0);
        let (ending, ended) = mpsc::channel();
        let (go, held) = mpsc::channel();

        // Two windows share an engine run that has a download under way.
        enter(&routes, &transfers, 1, window());
        enter(&routes, &transfers, 2, window());
        transfers.begin(7);
        *engine.lock().unwrap() = run(7, Some(Held { ending, go: held }));
        hub.store(70, Ordering::Release);
        assert_eq!(transfers.update(7, under_way(4), true), Some(true));
        // One closes. The other keeps the engine and the download.
        assert!(leave(&routes, &engine, &transfers, &hub, 2).is_none());
        assert_eq!(engine.lock().unwrap().as_ref().map(|running| running.generation), Some(7));
        assert_eq!((transfers.snapshot().len(), badge(), hub.load(Ordering::Acquire)), (1, 1, 70));

        std::thread::scope(|scope| {
            // A check that fails here lets the held engine go as it unwinds.
            let go = go;
            // The last window closes. Its engine's end is held, with the close that far.
            let close = scope.spawn(|| drop(leave(&routes, &engine, &transfers, &hub, 1)));
            ended.recv_timeout(HANG_GUARD).expect("the last window's close ended its engine");
            // A blank window opens now. It starts with no download of the run that ended,
            // and the badge has none.
            let (_, mut seen) = enter(&routes, &transfers, 3, window());
            assert!(seen.is_empty(), "a new window started with a download of the engine run that ended");
            assert_eq!((badge(), hub.load(Ordering::Acquire)), (0, 0));
            // The ended run's receiver still held an update. The list refuses it.
            assert_eq!(transfers.update(7, under_way(4), true), None);
            // The new window opens a page, which starts an engine run of its own.
            {
                let mut running = engine.lock().unwrap();
                assert!(running.is_none(), "the new window found the engine of the run that ended");
                transfers.begin(8);
                *running = run(8, None);
            }
            go.send(()).unwrap();
            close.join().unwrap();
            // The first window's close is over. The new window still has its engine and has
            // been shown nothing of the old run.
            assert_eq!(engine.lock().unwrap().as_ref().map(|running| running.generation), Some(8));
            assert!(!seen.refresh(&transfers) && seen.is_empty());
            assert_eq!(badge(), 0);
        });
    }
}

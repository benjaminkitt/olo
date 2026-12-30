//! A profile owns its Hub. Window loopers can move tabs between one
//! another without giving a page access to another profile's process.

use crate::{
    Msg,
    downloads::{Seen, Transfers},
    next_id, preferences,
    session::{Library, Store, Writers},
};
use olo_browser::profiles::Folder;
use olo_browser_engine::{Action, Backend, Change, Command, Engine, Event, Failure, Frame, Identity, Launch, PageTheme, Viewport};
use olo_kit::{ExternalBuffer, ExternalFrame, ExternalMemory, ExternalPlane, Messenger, settings::light_sites, words::tr};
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

/// What takes a run's commands.
trait Commands {
    fn send(&self, command: Command) -> io::Result<()>;
}

impl Commands for Engine {
    fn send(&self, command: Command) -> io::Result<()> {
        Engine::send(self, command)
    }
}

/// Gives `command` to engine run `run`. Another run, or none, refuses
/// it. A window asks one run for something by a number that run gave
/// it (a view, a download, a request), and the next run can use the
/// same number for something else.
fn deliver<E: Commands>(engine: &Mutex<Option<Running<E>>>, run: u64, command: Command) -> io::Result<()> {
    let running = engine.lock().unwrap();
    running.as_ref().filter(|running| running.generation == run).ok_or(io::ErrorKind::NotConnected)?.engine.send(command)
}

// Two window loopers can finish their page checks together. Count a
// window as gone as soon as it agrees to leave. Only the last one can
// stop the profile's downloads, and only those shown at approval. The
// approval names downloads of one engine run. Another run's download
// with one of those numbers was never asked about, so it is not
// approved, and each cancel goes to the approved run alone.
fn agree<E: Commands>(routes: &Mutex<Routes>, engine: &Mutex<Option<Running<E>>>, transfers: &Transfers, window: u64, run: u64, approved: &[u64]) -> Result<(), (u64, Vec<u64>)> {
    let mut routes = routes.lock().unwrap();
    let last = routes.windows.keys().all(|id| *id == window || routes.leaving.contains(id));
    let (now, pending) = if last { transfers.pending() } else { (run, Vec::new()) };
    if pending.iter().any(|id| now != run || approved.binary_search(id).is_err()) {
        return Err((now, pending));
    }
    routes.leaving.insert(window);
    drop(routes);
    for download in pending {
        let _ = deliver(engine, now, Command { id: None, view: 0, request: next_id(), action: Action::Cancel { download } });
    }
    Ok(())
}

/// Gives the engine run that is there the command `command` makes for
/// it, starting a run with `start` when there is none. Returns the
/// run's number. Both happen under one hold of the lock, so the
/// command reaches the run the caller is told and no other.
fn seat<E: Commands>(engine: &Mutex<Option<Running<E>>>, start: impl FnOnce() -> io::Result<Running<E>>, command: impl FnOnce(u64) -> Command) -> io::Result<u64> {
    let mut running = engine.lock().unwrap();
    let running = match &mut *running {
        Some(running) => running,
        empty => empty.insert(start()?),
    };
    running.engine.send(command(running.generation))?;
    Ok(running.generation)
}

#[derive(Default)]
struct Routes {
    library: Arc<Library>,
    windows: HashMap<u64, Messenger<Msg>>,
    leaving: HashSet<u64>,
    players: HashMap<u64, Messenger<Msg>>,
    active: Option<u64>,
}

/// GPU recovery can keep the same engine run. Remember which views
/// were already open and which child views Hub had offered by then.
#[derive(Clone, Copy, Default)]
pub struct GpuStop {
    pub run: u64,
    pub before: u64,
    pub last_child: u64,
}

impl GpuStop {
    pub fn affects(self, tab: &crate::Tab) -> bool {
        tab.on(self.run) && (tab.open_request < self.before || tab.adopting_view.is_some_and(|token| token <= self.last_child))
    }
}

pub struct Profile {
    pub folder: Arc<Folder>,
    pub number: u64,
    pub watch: Arc<crate::watchdog::Watch>,
    pub private: bool,
    pub light_sites: Arc<light_sites::List>,
    pub store: Option<Store>,
    pub recent: crate::passwords::Recent,
    pub hub: AtomicU32,
    pub gpu_stop: Mutex<GpuStop>,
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
    pub memory: ExternalMemory,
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
            folder,
            store,
            recent: Default::default(),
            transfers: Transfers::new(number, reports),
            hub: AtomicU32::new(0),
            gpu_stop: Mutex::default(),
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

    /// The unfinished downloads, with the engine run they belong to.
    pub fn pending_downloads(&self) -> (u64, Vec<u64>) {
        self.transfers.pending()
    }

    /// Counts `window` as gone if it may go. `approved` names the
    /// downloads of engine run `run` that the person agreed to stop. A
    /// refusal gives the downloads to ask about, with their run.
    pub fn finish_window(&self, window: u64, run: u64, approved: &[u64]) -> Result<(), (u64, Vec<u64>)> {
        agree(&self.routes, &self.engine, &self.transfers, window, run, approved)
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

    /// Opens a view for `id` with the action `open` makes for the engine
    /// run it will be on, starting the engine when none runs. Returns
    /// the run and request numbers. Allocate the request under the engine
    /// lock to order Open and the GPU stop together.
    pub fn open(self: &Arc<Self>, check: Option<olo_browser_engine::Verification>, id: Identity, open: impl FnOnce(u64) -> Action) -> io::Result<(u64, u64)> {
        if id.profile != self.number {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut request = 0;
        let run = seat(
            &self.engine,
            || self.start(check),
            |run| {
                request = next_id();
                Command { id: Some(id), view: 0, request, action: open(run) }
            },
        )?;
        Ok((run, request))
    }

    fn launch(&self, root: PathBuf, dark: bool, layouts: olo_kit::ExternalLayouts) -> io::Result<Launch> {
        // The first profile can exist before the desktop sends its settings.
        // Tabs wait for that answer before starting a worker.
        let backend = preferences::backend();
        let olo_kit::ExternalLayouts { mut modifiers, gpu, bitmap_only } = layouts;
        // Hardware Agent Screens follow the desktop path. Only a deliberate
        // software screen can start without GPU buffers. Chromium also needs
        // the device number from version 4 of linux-dmabuf.
        let software = bitmap_only && (self.agent || std::env::var("OLO_HEADLESS_RENDERER").as_deref() == Ok("software"));
        if !software && (modifiers.is_empty() || backend == Backend::Chromium && gpu.is_none()) {
            return Err(io::Error::other(gpu_start_error()));
        }
        // The desktop's favorites come first.
        modifiers.truncate(olo_browser_engine::MAX_MODIFIERS);
        Ok(Launch {
            backend,
            root,
            // The engine allocates a fresh directory for each private run.
            profile: if self.private { olo_xdg::runtime_dir() } else { self.folder.engine_profile(backend) },
            memory_limit_mib: 0,
            private: self.private,
            agent: self.agent,
            spelling: !self.private && !self.agent,
            dark,
            language: olo_kit::words::current().code.to_owned(),
            software: Some(software),
            modifiers,
            gpu,
        })
    }

    // Called with the engine's lock held.
    fn start(self: &Arc<Self>, check: Option<olo_browser_engine::Verification>) -> io::Result<Running> {
        let root = engine_directory().map_err(|error| io::Error::new(error.kind(), verification_error(error)))?;
        let theme = preferences::page_theme(self.light_sites.hosts().unwrap_or_default());
        let layouts = olo_kit::external_layouts(u32::from_le_bytes(*b"XR24"));
        let options = self.launch(root, theme.dark, layouts)?;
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
            compositor_gpu: options.gpu,
            modifiers: options.modifiers.clone(),
            gpu: false,
            last_child: 0,
        };
        let watch = self.watch.clone();
        let engine = Engine::start(options, check, move |pid| watch.attach(pid), move |event| receiver.receive(event))?;
        // The first window to start the Hub queues its theme before any
        // window can open a view, even while verification is in progress.
        engine.send(Command { id: None, view: 0, request: next_id(), action: Action::Theme(theme.clone()) })?;
        // The receiver waits for the engine's lock, so the list takes this run's updates
        // from the first one on.
        self.transfers.begin(generation);
        Ok(Running { generation, engine, theme })
    }

    /// Sends engine run `run` a command about something of that run.
    /// It fails with `NotConnected` once that run has gone.
    pub fn send(&self, run: u64, id: Option<Identity>, view: u64, request: u64, action: Action) -> io::Result<()> {
        if id.is_some_and(|i| i.profile != self.number) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        deliver(&self.engine, run, Command { id, view, request, action })
    }

    /// Asks the engine that runs now, whichever run it is, for something
    /// about the profile as a whole.
    pub fn ask(&self, action: Action) {
        let running = self.engine.lock().unwrap();
        if let Some(running) = running.as_ref() {
            let _ = running.engine.send(Command { id: None, view: 0, request: next_id(), action });
        }
    }

    pub fn reply(&self, generation: u64, action: Action) {
        let _ = deliver(&self.engine, generation, Command { id: None, view: 0, request: next_id(), action });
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
    compositor_gpu: Option<u64>,
    modifiers: Vec<u64>,
    gpu: bool,
    last_child: u64,
    buffers: HashMap<(u64, i32), u64>,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.video(crate::media::Event::Disconnected);
    }
}

// Hub leaves a PID file while it owns the profile. It can survive a crash,
// so verify the profile argument and the live chain back to a different
// Browser. Taking Hub's own lock here could interrupt a handoff.
fn other_browser(profile: &std::path::Path) -> Option<i32> {
    use olo_protocol::program::born;
    use rustix::fs::{Mode, OFlags, open};
    use std::io::Read;

    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY;
    let file = File::from(open(profile.join("runtime/Ladybird.pid"), flags, Mode::empty()).ok()?);
    let mut text = String::new();
    if !file.metadata().ok()?.is_file() || file.take(17).read_to_string(&mut text).ok()? > 16 {
        return None;
    }
    let hub = text.trim().parse::<i32>().ok().filter(|&pid| pid > 1)?;
    let hub_id @ (worker, _) = born(hub).ok()??;
    let worker_id @ (browser, _) = born(worker).ok()??;
    if browser <= 1 || browser == std::process::id() as i32 {
        return None;
    }
    for (pid, name) in [(hub, "ladybird-hub"), (worker, "olo-browser-engine"), (browser, "olo-browser")] {
        if std::fs::read_link(format!("/proc/{pid}/exe")).ok()?.file_name()?.to_str()?.trim_end_matches(" (deleted)") != name {
            return None;
        }
    }
    let mut args = Vec::new();
    File::open(format!("/proc/{hub}/cmdline")).ok()?.take(128 * 1024).read_to_end(&mut args).ok()?;
    let path = profile.as_os_str().as_encoded_bytes();
    if !args.ends_with(&[0]) || !args.split(|&b| b == 0).any(|arg| arg.strip_prefix(b"--profile-path=") == Some(path)) {
        return None;
    }
    (born(worker).ok()?? == worker_id && born(hub).ok()?? == hub_id).then_some(browser)
}

fn gpu_start_error() -> &'static str {
    tr("Browser couldn’t start GPU rendering. Check your graphics driver and reload the page.")
}

fn verification_error(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound { tr("Reinstall Browser to restore the missing engine.").to_owned() } else { crate::about::failed_verification(preferences::backend()) }
}

impl Receiver {
    fn video(&self, event: crate::media::Event) -> bool {
        crate::app(crate::AppEvent::Video(self.owner.clone(), self.generation, event));
        true
    }

    fn receive(&mut self, mut event: Event) -> bool {
        let Some(owner) = self.owner.upgrade() else { return false };
        {
            let mut running = owner.engine.lock().unwrap();
            if running.as_ref().is_none_or(|r| r.generation != self.generation) {
                return false;
            }
            match event.change {
                Change::GpuUnsupported => {
                    let message = match preferences::backend() {
                        Backend::Ladybird => tr("This Ladybird build lacks GPU support. Update Olo to use Browser."),
                        Backend::Chromium => gpu_start_error(),
                    };
                    event.change = Change::Lost(Failure::Other(io::Error::other(message)));
                }
                Change::Ready { gpu: false, .. } if !self.modifiers.is_empty() => {
                    event.change = Change::Lost(Failure::Other(io::Error::other(gpu_start_error())));
                }
                Change::AppGpuPaintingChanged { gpu_painting_enabled } => {
                    if !self.modifiers.is_empty() && self.gpu != gpu_painting_enabled {
                        self.gpu = gpu_painting_enabled;
                        if !self.gpu {
                            // Keep the failure after another tab restarts painting.
                            *owner.gpu_stop.lock().unwrap() = GpuStop { run: self.generation, before: next_id(), last_child: self.last_child };
                            drop(running);
                            owner.broadcast(|| Msg::GpuStopped(self.generation));
                        }
                    }
                    return true;
                }
                Change::Related { token, url: None, .. } => {
                    // Related.inc numbers the offers in order. A child
                    // can wait for a window while its compositor dies.
                    self.last_child = token;
                    if !self.gpu && !self.modifiers.is_empty() {
                        owner.gpu_stop.lock().unwrap().last_child = token;
                    }
                }
                _ => {}
            }
            if let Change::Lost(failure) = event.change {
                // The run ends under the lock that begins the next one, and its downloads
                // go with it.
                let ended = running.take();
                owner.transfers.end();
                let starting = owner.hub.swap(0, Ordering::AcqRel) == 0;
                drop(running);
                drop(ended);
                let backend = preferences::backend();
                let error = match failure {
                    Failure::Missing => crate::about::missing_engine(backend),
                    Failure::Verification(error) => verification_error(error),
                    Failure::Other(error) => error.to_string(),
                    Failure::Exited(exit) => {
                        let busy = starting
                            && !owner.private
                            && match (backend, exit.code()) {
                                // Ladybird reports any startup failure as exit 1.
                                (Backend::Ladybird, Some(1)) => other_browser(&owner.folder.engine_profile(backend)).is_some(),
                                // Chromium reports a locked profile or a running process it notified.
                                (Backend::Chromium, Some(21 | 24)) => true,
                                _ => false,
                            };
                        if busy {
                            tr("Another copy of Browser is using this profile. Close that copy, then reload the page.").to_owned()
                        } else {
                            olo_kit::tr!("{} stopped ({}).", backend.name(), exit)
                        }
                    }
                };
                owner.broadcast(|| Msg::DownloadsChanged(true));
                owner.broadcast(|| Msg::Lost(self.generation, error.clone()));
                return false;
            }
            if let Change::Ready { hub, gpu } = event.change {
                // Kept under the lock, so an ended run's late word cannot follow the next
                // run's.
                owner.hub.store(hub, Ordering::Release);
                self.gpu = gpu;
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
                let _ = owner.send(self.generation, id, player, next_id(), Action::PipEnd { keep_playing: true });
            }
            if let Change::Related { token, .. } = change {
                let _ = owner.send(self.generation, None, 0, next_id(), Action::ForgetRelated { token });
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
            // An engine can switch a single view to bitmaps without a
            // compositor restart or a separate fallback event.
            if !self.modifiers.is_empty() && (frame.fourcc.is_none() || !self.gpu) {
                route.send(Msg::Event(self.generation, Box::new(Event { id: Some(id), view, change: Change::Fallback })));
                return true;
            }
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
            route.send(Msg::Event(self.generation, Box::new(Event { id, view, change })));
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
            refused: None,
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
        let frame = ExternalFrame::checked(buffer, memory, [frame.width, frame.height], frame.damage, reject)?.for_compositor(self.compositor_gpu);
        #[cfg(any(debug_assertions, feature = "development"))]
        let frame = match ticket {
            Some(ticket) => frame.on_submit(move |_| ticket.mark("submitted")).on_presentation(move |outcome| ticket.presentation(outcome)),
            None => frame,
        };
        Ok(Presentation {
            viewport,
            memory,
            frame,
            #[cfg(any(debug_assertions, feature = "development"))]
            ticket,
        })
    }
}

#[cfg(test)]
mod gpu_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads::{Reports, under_way};
    use std::{sync::mpsc, time::Duration};

    // Ends a broken test. Nothing here is timed.
    const HANG_GUARD: Duration = Duration::from_secs(75);

    #[test]
    fn a_later_engine_setting_leaves_ordinary_and_private_launches_on_the_startup_engine() {
        use olo_protocol::browser::Engine;
        let Some(opened) = crate::window_test::open("profile::tests::a_later_engine_setting_leaves_ordinary_and_private_launches_on_the_startup_engine") else { return };
        let mut settings = olo_protocol::Settings::default();
        settings.browser.engine = Some(Engine::Chromium);
        preferences::received(Some(settings.clone()));
        // The headless window has no compositor. Give its launches the
        // same hardware offer before and after the preference changes.
        fn desktop() -> olo_kit::ExternalLayouts {
            olo_kit::ExternalLayouts { gpu: Some(1), modifiers: vec![0], bitmap_only: false }
        }
        let first = opened.with(|browser, _| browser.profile.launch("/engine".into(), false, desktop()).unwrap());
        assert_eq!(first.software, Some(false));
        assert_eq!(first.backend, Backend::Chromium);
        assert_eq!(first.profile, olo_xdg::data_dir().join("Browser/Chromium"));

        settings.browser.engine = Some(Engine::Ladybird);
        preferences::received(Some(settings));
        let (restart, private) = opened.with(|browser, _| {
            let private = Profile::new(true, browser.profile.folder.clone(), &mut Writers::default(), Arc::default(), Arc::default());
            (browser.profile.launch("/engine".into(), false, desktop()).unwrap(), private.launch("/engine".into(), false, desktop()).unwrap())
        });
        assert_eq!((restart.backend, restart.profile), (Backend::Chromium, first.profile));
        assert_eq!(private.backend, Backend::Chromium);
        assert!(private.private && !private.spelling);
        assert_eq!(private.profile, olo_xdg::runtime_dir());
        opened.close();
    }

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

    fn run<E>(generation: u64, engine: E) -> Option<Running<E>> {
        Some(Running { generation, engine, theme: PageTheme { dark: false, force_dark: false, exceptions: Arc::default() } })
    }

    /// A command's request number, and the download it asks to stop.
    type Taken = (u64, Option<u64>);

    /// Stands in for an engine. It keeps what it is sent.
    #[derive(Clone, Default)]
    struct Asked(Arc<Mutex<Vec<Taken>>>);

    impl Commands for Asked {
        fn send(&self, command: Command) -> io::Result<()> {
            let stop = match command.action {
                Action::Cancel { download } => Some(download),
                _ => None,
            };
            self.0.lock().unwrap().push((command.request, stop));
            Ok(())
        }
    }

    impl Asked {
        fn taken(&self) -> Vec<Taken> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    fn command(request: u64, action: Action) -> Command {
        Command { id: None, view: 0, request, action }
    }

    /// A tab's commands name the engine run its view was opened on.
    #[test]
    fn a_view_opens_on_the_engine_run_its_tab_is_told_and_no_other_run_takes_its_commands() {
        let engine = Mutex::new(None);
        let (seven, eight) = (Asked::default(), Asked::default());
        // The command to open a view is made for the run it goes to. Here its request
        // number says which.
        let open = |run| command(run, Action::Processes);
        // No engine runs. Opening a view starts one and tells the tab which.
        assert_eq!(seat(&engine, || Ok(run(7, seven.clone()).unwrap()), open).unwrap(), 7);
        // A second view opens on the run that is there.
        assert_eq!(seat(&engine, || panic!("a second engine was started over one that runs"), open).unwrap(), 7);
        assert_eq!(seven.taken(), [(7, None), (7, None)]);
        // That run goes, and another window starts the next before the first tab's window
        // hears of it.
        *engine.lock().unwrap() = None;
        assert_eq!(seat(&engine, || Ok(run(8, eight.clone()).unwrap()), open).unwrap(), 8);
        // The next run numbers its own views and downloads from the start, so the first
        // tab's command is refused.
        let refused = deliver(&engine, 7, command(1, Action::Cancel { download: 4 }));
        assert_eq!(refused.map_err(|error| error.kind()), Err(io::ErrorKind::NotConnected));
        deliver(&engine, 8, command(2, Action::Cancel { download: 4 })).unwrap();
        assert_eq!(eight.taken(), [(8, None), (2, Some(4))]);
        // An engine that fails to start leaves none, and the tab is told so.
        *engine.lock().unwrap() = None;
        let failed = seat(&engine, || Err::<Running<Asked>, _>(io::ErrorKind::NotFound.into()), open);
        assert_eq!(failed.map_err(|error| error.kind()), Err(io::ErrorKind::NotFound));
        assert!(engine.lock().unwrap().is_none());
    }

    /// The person agreed to stop an engine run's downloads so that the last window could close.
    #[test]
    fn agreeing_to_stop_an_engine_runs_downloads_stops_none_of_the_next_runs() {
        let looper = olo_kit::app_kit::Looper::new("windows");
        let routes = Mutex::new(Routes::default());
        let (reports, _) = Reports::held();
        let transfers = Transfers::new(1, reports);
        let (seven, eight) = (Asked::default(), Asked::default());
        let engine = Mutex::new(run(7, seven.clone()));
        enter(&routes, &transfers, 1, Messenger::new(looper.handle(), |_, _: Msg| {}));
        transfers.begin(7);
        transfers.update(7, under_way(4), true);
        // The window asks about the one download, and the person agrees to stop it.
        assert_eq!(transfers.pending(), (7, vec![4]));
        // Before the window acts on the answer its engine goes. A page starts the next
        // run, whose first download is numbered 4 as well.
        *engine.lock().unwrap() = None;
        transfers.end();
        transfers.begin(8);
        *engine.lock().unwrap() = run(8, eight.clone());
        transfers.update(8, under_way(4), true);
        // The answer was about the other download. The window stays and is given this
        // one to ask about.
        assert_eq!(agree(&routes, &engine, &transfers, 1, 7, &[4]), Err((8, vec![4])));
        assert!(!routes.lock().unwrap().leaving.contains(&1));
        assert!(seven.taken().is_empty() && eight.taken().is_empty(), "a download was stopped that nobody agreed to stop");
        // The person agrees again. That download is stopped and the window goes.
        assert_eq!(agree(&routes, &engine, &transfers, 1, 8, &[4]), Ok(()));
        assert!(routes.lock().unwrap().leaving.contains(&1));
        assert_eq!(eight.taken().iter().map(|(_, stop)| *stop).collect::<Vec<_>>(), [Some(4)]);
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
        assert_eq!((transfers.seen().len(), badge(), hub.load(Ordering::Acquire)), (1, 1, 70));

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

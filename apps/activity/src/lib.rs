//! Activity Monitor: everything the machine is doing, live. A sidebar of
//! sections (a Mac's Activity Monitor and Haiku's ActivityMonitor, met
//! halfway): an overview of cards, every process (as a list or a tree,
//! searched and filtered with the kit's search; inspect one for its
//! threads, open files, memory, environment and limits; signal, renice,
//! pin to cores), the CPU (each core, frequencies, governors), memory
//! (zram, pressure, every counter), disks and volumes, the network and
//! its connections, the GPU and who uses it, sensors and the battery, the
//! system's tunables, and Haiku-style graphs of whatever you choose.
//!
//! Everything is measured on a worker thread (sample.rs), never the UI
//! thread; graphs scroll smoothly between samples, a pixel at a time. With
//! full access (helper.rs: the same program as root, through polkit) it
//! sees and does everything; without, what this account may.
//!
//! On olo-kit: the app's looper is a hub ([`Hub`]). The samplers, the
//! helper and the windows tell it things ([`Msg`], through the app's
//! proxy); it keeps who measures and what this app may do, and tells
//! the main window (the [`Activity`] view, on its window's looper) and
//! each inspector (on its own) what they show.

mod actions;
mod details;
mod example;
pub use example::{EXAMPLE_PROCESSES, ExampleDetail, ExampleSeries, example_caption, example_detail, example_series};
// (Its GPUs, shared with Deskbar's widgets.)
use olo_system::gpu_load as gpus;
mod helper;
mod hosted;
mod inspector;
mod monitor;
pub use monitor::{monitor_section, validate_monitor};
use olo_system::netdiag;
mod palms;
mod processes;
mod sample;
mod sections;
mod smart;

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::{Arc, atomic::Ordering, mpsc},
    time::Instant,
};

use actions::{Action, Refusal};
use details::Details;
use helper::{FromHelper, Helper, ToHelper, Way};
pub use hosted::HostedActivity;
use hosted::{Browser, Route};
use olo_kit::{
    Child, ClickEvent, ClipboardItem, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, LocalWindow, Menu, MenuBar, ParentElement as _, ScrollHandle, Styled as _,
    View, WindowCx, WindowHandle, WindowOptions, clipboard, div,
    instance::{self, Launch},
    metrics as m, px,
    search::{SearchEvent, SearchField, search_field},
    widgets::{AlertFrame, Button, ListModel, MenuField, Sidebar, TextControl, TextField, TextFieldEvent, button_row, open_alert, paragraph, sidebar::Row, text_field},
};
use olo_system::process::Id;
use sample::{Connection, Proc, Sample, Source, System};
use serde::{Deserialize, Serialize};

const APP_ID: &str = "olo.activity";

/// How long graphs remember (the longest span offered, and some).
const KEEP_SECONDS: f64 = 31.0 * 60.0;
const INTERVALS: [(u64, &str); 5] = [(250, "¼ Second"), (500, "½ Second"), (1000, "1 Second"), (2000, "2 Seconds"), (5000, "5 Seconds")];
const SPANS: [(u32, &str); 4] = [(60, "1 Minute"), (300, "5 Minutes"), (900, "15 Minutes"), (1800, "30 Minutes")];
/// Overview uses the same widths in the monitor and the fixed preview.
pub const SIDEBAR_WIDTH: f32 = 176.0;
pub const OVERVIEW_MIN_WIDTH: f32 = 250.0;
/// The space a section keeps beside the sidebar before it gives way to a menu.
const CONTENT_LEAST: f32 = 360.0;
/// The least window width fits a vertical third of the smallest screen
/// beside Deskbar (349 points of content).
const MIN_WIDTH: f32 = 346.0;
/// The least window height fits a horizontal third of the smallest screen.
const MIN_HEIGHT: f32 = 220.0;
const PROCESS_HINT: &str = "Search: name, command, user:, state:, kind:";
const CONNECTION_HINT: &str = "Address, port, program or state";

/// The sidebar draws its own divider. The section fills the remaining width.
pub fn section_layout(window_width: f32, sidebar_width: f32) -> (bool, f32) {
    let beside = window_width - sidebar_width;
    if beside >= CONTENT_LEAST { (true, beside) } else { (false, window_width) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    #[default]
    Overview,
    Processes,
    /// The supervisor's work (Preferences ▸ Performance).
    Supervisor,
    Cpu,
    Memory,
    Disks,
    Network,
    Gpu,
    /// Each display's frames: how app_server keeps up (`Request::Frames`).
    Displays,
    /// The pointer, the touchpad and what's done with each kind of input.
    Inputs,
    /// The models on this computer: brush's command suggestions
    /// (olo-complete's account of itself).
    Ai,
    Sensors,
    System,
    Graphs,
}

impl Section {
    pub const ALL: [Section; 14] = [
        Section::Overview,
        Section::Processes,
        Section::Supervisor,
        Section::Cpu,
        Section::Memory,
        Section::Disks,
        Section::Network,
        Section::Gpu,
        Section::Displays,
        Section::Inputs,
        Section::Ai,
        Section::Sensors,
        Section::System,
        Section::Graphs,
    ];
    /// The sections with keys, ⌘1 to ⌘9 in this order (as
    /// `olo_protocol::app_keys` lists them).
    const KEYED: [Section; 9] = [Section::Overview, Section::Processes, Section::Cpu, Section::Memory, Section::Disks, Section::Network, Section::Gpu, Section::Sensors, Section::System];

    pub fn name(self) -> &'static str {
        match self {
            Section::Overview => "Overview",
            Section::Processes => "Processes",
            Section::Supervisor => "Supervisor",
            Section::Cpu => "CPU",
            Section::Memory => "Memory",
            Section::Disks => "Disks",
            Section::Network => "Network",
            Section::Gpu => "GPU",
            Section::Displays => "Displays",
            Section::Inputs => "Inputs",
            Section::Ai => "AI",
            Section::Sensors => "Sensors",
            Section::System => "System",
            Section::Graphs => "Graphs",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Section::Overview => "activity",
            Section::Processes => "process",
            Section::Supervisor => "performance",
            Section::Cpu => "cpu",
            Section::Memory => "memory",
            Section::Disks => "disk",
            Section::Network => "network",
            Section::Gpu => "gpu",
            Section::Displays => "display",
            Section::Inputs => "touchpad",
            Section::Ai => "ai",
            Section::Sensors => "sensors",
            Section::System => "system",
            Section::Graphs => "disk-usage",
        }
    }

    fn command(self) -> String {
        format!("section:{}", serde_json::to_string(&self).unwrap_or_default().trim_matches('"'))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Each of the Graphs section's graphs: its sources, by key.
    pub views: Vec<Vec<String>>,
    pub interval_ms: u64,
    pub section: Section,
    /// The process list's sort column and direction.
    pub sort: Option<(usize, bool)>,
    pub search: String,
    pub tree: bool,
    /// Seconds a graph shows.
    pub span: u32,
    pub ask_full_access: bool,
    /// Only the host can say whether this particular window may ask.
    #[serde(skip)]
    helper_available: Option<bool>,
    /// Graphs scroll smoothly between samples, a device pixel at a time.
    pub smooth: bool,
    pub connections_sort: Option<(usize, bool)>,
    /// How many columns the process list had when `sort` was saved (0:
    /// from before Sent and Received came in at 8, `migrate`).
    #[serde(default)]
    pub columns: usize,
}

/// The process list's columns now.
const COLUMNS: usize = 14;

impl Settings {
    fn can_ask(&self) -> bool {
        self.helper_available.unwrap_or_else(|| helper::way() != Way::Off)
    }

    /// Settings saved by an older Activity Monitor, brought up to date.
    fn migrate(mut self) -> Settings {
        if self.columns < COLUMNS {
            // Sent and Received went in before Nice.
            if let Some((col, _)) = self.sort.as_mut()
                && *col >= 8
            {
                *col += 2;
            }
            self.columns = COLUMNS;
        }
        self
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            views: vec![vec!["cpu".into(), "memory".into(), "cached".into()], vec!["net-rx".into(), "net-tx".into(), "disk-read".into(), "disk-write".into()]],
            interval_ms: 1000,
            section: Section::Overview,
            sort: Some((3, false)),
            search: String::new(),
            tree: false,
            span: 60,
            ask_full_access: true,
            helper_available: None,
            smooth: true,
            connections_sort: None,
            columns: COLUMNS,
        }
    }
}

fn settings_path() -> std::path::PathBuf {
    olo_xdg::config_dir().join("activity.json")
}

/// What the app is told (through its proxy, by the samplers, the helper
/// and its windows), and what it tells the main window.
pub enum Msg {
    ForSession(u64, Box<Msg>),
    MonitoringApproved(Option<usize>),
    /// The embedded view's own preferences, read after Start Monitoring.
    Preferences(Result<Option<Box<Settings>>, String>),
    /// From the sampler here (false) or the helper's (true).
    Sources(Vec<Source>, bool),
    Sample(Box<Sample>, bool),
    Details(Id, Result<Box<Details>, String>),
    Helper(Option<FromHelper>),
    /// What the supervisor published (`olo-supervisor.json`).
    Supervisor(Box<olo_protocol::performance::SupervisorState>),
    /// The names on the Background list (Preferences ▸ Performance).
    Background(Arc<Vec<String>>),
    /// How each display keeps up, whether drops are captured, and the
    /// pointer's reports (`Request::Frames`, from `frames_poller`).
    Frames(Vec<olo_protocol::DisplayFrames>, bool, olo_protocol::PointerHealth, olo_protocol::TouchHealth, olo_protocol::InputActivity),
    /// Whether brush's suggestions are on, and olo-complete's account
    /// (None: not running), from `model_poller`.
    Model(bool, Option<Box<olo_complete::protocol::Stats>>),
    /// Touches lifted since the last report while Inputs is open.
    Palms(palms::Report),

    // A window's, to the app.
    /// The main window's settings changed: kept, and inspectors told.
    Settings(Box<Settings>),
    /// What's measured changed (`sample::Control`): whoever measures is told.
    Wants,
    /// With full access: the helper does these.
    Act(Vec<Action>),
    /// Something was done: the inspected are measured again now, not at
    /// the next sample.
    Acted,
    /// Ask for full access (polkit asks for the password), and do these
    /// once it comes.
    GetAccess(Vec<Action>),
    /// Open (or bring forward) a process's inspector at a tab, with what
    /// the asker knows of it.
    Inspect(Id, usize, Option<Box<inspector::Seen>>),
    InspectorClosed(Id),
    /// A command from an inspector's menus that is the app's.
    Command(String),

    // The app's, to the main window.
    Access(Access),
    Alert(String),
    /// From the main window's own dialogs: do these.
    Do(Vec<Action>),
    /// What came of a change to the Background list made there.
    Said(processes::Said),
}

/// Tells the app (its looper, from any thread).
pub fn tell(msg: Msg) {
    olo_kit::proxy().send(msg);
}

/// How often what only the sidebar shows of a section is asked for,
/// while another section shows: its row's figure is over the last
/// minute (frames dropped, the pointer's gaps, suggestions taken), and
/// every row has its figure from the start and keeps it current, as
/// CPU's and Memory's do (Ben, 2026-11-17: "several of the side menu
/// items like AI, Inputs and probably others don't show a value or say
/// Off until I click them and then they have values. they should all
/// update properly"). They were asked for only while their own section
/// showed.
const SIDEBAR_PACE: std::time::Duration = std::time::Duration::from_secs(5);
const SHOWN_PACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Asks olo-complete how its model does: at once as the app starts and
/// when the AI section comes to show, every second while it shows, and
/// every few while another does (`want`: whether it shows; the
/// sidebar's row has its figure either way). It answers in
/// microseconds; one not running is asked nothing (the socket refuses
/// at once).
fn model_poller(send: impl Fn(Msg) + Send + 'static, rx: mpsc::Receiver<bool>) {
    use olo_complete::protocol::{self, Reply, Request, Settings};
    let mut want = false;
    loop {
        match rx.recv_timeout(if want { SHOWN_PACE } else { SIDEBAR_PACE }) {
            Ok(w) => want = w,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        // (Headless: a model a while in use, to look at.)
        if std::env::var_os("OLO_ACTIVITY_DEMO_AI").is_some() {
            send(Msg::Model(true, Some(Box::new(protocol::demo_stats()))));
            continue;
        }
        let on = Settings::load().enabled;
        let stats = match on.then(|| protocol::ask(&Request::Stats, std::time::Duration::from_millis(200))).flatten() {
            Some(Reply::Stats(s)) => Some(Box::new(s)),
            _ => None,
        };
        send(Msg::Model(on, stats));
    }
}

/// The touchpad to look at under OLO_ACTIVITY_DEMO_FRAMES: a MacBook's,
/// its trained palm model in use.
fn demo_touch() -> olo_protocol::TouchHealth {
    olo_protocol::TouchHealth {
        reports_second: 125,
        reports_minute: 6_480,
        latency_p50_us: 410,
        latency_p99_us: 1_900,
        latency_max_us: 3_600,
        filter: true,
        model: true,
        trained: 1_793_577_600,
        contacts: 412,
        palms_caught: 0.97,
        fingers_lost: 0.012,
        nice: -10,
        realtime: false,
        util_min: 1024,
    }
}

/// Displays to look at under OLO_ACTIVITY_DEMO_FRAMES (a headless
/// session has none): a 5K at 60 Hz with a video playing and drops, a
/// 120 Hz built-in, a resting one.
fn demo_frames() -> Vec<olo_protocol::DisplayFrames> {
    use olo_protocol::DisplayFrames;
    vec![
        DisplayFrames {
            output: "DP-1".into(),
            refresh_mhz: 60_000,
            fps: 48.0,
            frames: 184_211,
            late: 1_902,
            late_minute: 7,
            render_min_us: 410,
            render_p50_us: 4_900,
            render_p95_us: 7_400,
            render_max_us: 9_600,
            budget_us: 9_750,
            delay_us: 6_917,
            cursor_plane: true,
            scanout: "1 on a plane; 7 drawn (1 overlaps, 6 not tried)".into(),
            resting: false,
        },
        DisplayFrames {
            output: "eDP-1".into(),
            refresh_mhz: 120_000,
            fps: 120.0,
            frames: 402_118,
            late: 3,
            late_minute: 0,
            render_min_us: 180,
            render_p50_us: 700,
            render_p95_us: 2_900,
            render_max_us: 4_100,
            budget_us: 4_125,
            delay_us: 4_208,
            cursor_plane: true,
            scanout: "1 on a plane; 7 drawn (1 overlaps, 6 not tried)".into(),
            resting: false,
        },
        DisplayFrames {
            output: "DP-2".into(),
            refresh_mhz: 60_000,
            fps: 0.0,
            frames: 9_120,
            late: 0,
            late_minute: 0,
            render_min_us: 90,
            render_p50_us: 110,
            render_p95_us: 700,
            render_max_us: 1_300,
            budget_us: 6_667,
            delay_us: 10_000,
            cursor_plane: false,
            scanout: "0 on a plane; 3 drawn (3 not tried)".into(),
            resting: true,
        },
    ]
}

/// To `frames_poller`: whether the Displays section shows (asking every
/// second while it does), and to capture drops or not.
enum FramesAsk {
    Want(bool),
    Capture(bool),
}

/// Asks app_server how each display and the pointer keep up: at once as
/// the app starts and when the Displays or Inputs section comes to
/// show, every second while one shows, and every few while another does
/// (the sidebar's rows have their figures either way: `SIDEBAR_PACE`).
/// Capturing drops is app_server's to do (`CaptureDrops`).
fn frames_poller(send: impl Fn(Msg) + Send + 'static, rx: mpsc::Receiver<FramesAsk>) {
    use olo_protocol::{Client, Reply, Request};
    let mut want = false;
    let mut capture = false;
    let mut client: Option<Client> = None;
    loop {
        match rx.recv_timeout(if want { SHOWN_PACE } else { SIDEBAR_PACE }) {
            Ok(FramesAsk::Want(w)) => want = w,
            Ok(FramesAsk::Capture(on)) => {
                capture = on;
                if client.is_none() {
                    client = Client::connect().ok();
                }
                if let Some(c) = client.as_mut()
                    && c.request(&Request::CaptureDrops { on }).is_err()
                {
                    client = None;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        // (Headless test sessions have no displays: made-up ones to look at.)
        if std::env::var_os("OLO_ACTIVITY_DEMO_FRAMES").is_some() {
            send(Msg::Frames(
                demo_frames(),
                capture,
                olo_protocol::PointerHealth { reports_second: 998, gaps_minute: 3, longest_gap_us: 31_000, interval_us: 1_000 },
                demo_touch(),
                olo_protocol::InputActivity { clicks_minute: 42, scrolls_minute: 1_280, gestures_minute: 7, keys_minute: 310 },
            ));
            continue;
        }
        if client.is_none() {
            client = Client::connect().ok();
        }
        let Some(c) = client.as_mut() else { continue };
        match c.request(&Request::Frames) {
            Ok(Reply::Frames { displays, capture, pointer, touch, inputs, .. }) => send(Msg::Frames(displays, capture, pointer, touch, inputs)),
            _ => client = None,
        }
    }
}

/// What this app may see and do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Access {
    /// What this account may.
    Mine,
    /// polkit is asking for the password.
    Asking,
    Full,
}

/// How long the frames' figures are kept (the longest a graph shows).
pub const FRAME_HISTORY_SECONDS: f64 = 1800.0;

/// The busiest processes at a moment, for looking back from a graph.
pub struct Moment {
    pub at: f64,
    pub cpu: Vec<(Id, String, f64)>,
    pub disk: Vec<(Id, String, f64)>,
}

/// The person's own user ID: the processes they may change without help.
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// What every window knows of the app, as the hub last said: an
/// inspector's menus, graph and tabs go by it.
#[derive(Clone)]
pub struct Shared {
    route: Route,
    pub settings: Settings,
    pub access: Access,
    /// The sections this machine has.
    pub sections: Vec<Section>,
    pub supervisor: Arc<olo_protocol::performance::SupervisorState>,
    /// The names on the Background list.
    pub background: Arc<Vec<String>>,
    /// When the app started: samples' times count from it.
    pub clock: Instant,
}

impl Shared {
    fn new(settings: Settings, route: Route) -> Self {
        Self { route, settings, access: Access::Mine, sections: sections_for(false, false), supervisor: Default::default(), background: Default::default(), clock: Instant::now() }
    }

    /// The time graphs show at their right edge, the latest sample
    /// having come at `last`: an interval behind it, so their lines
    /// reach the edge and scroll smoothly into it rather than jump at
    /// each sample. A clock for `Graph::live`.
    pub fn graph_clock(&self, last: Option<f64>) -> impl Fn() -> f64 + 'static {
        let (clock, interval, smooth) = (self.clock, self.settings.interval_ms as f64 / 1000.0, self.settings.smooth);
        move || graph_now(clock.elapsed().as_secs_f64(), last, interval, smooth)
    }
}

fn graph_now(t: f64, last: Option<f64>, interval: f64, smooth: bool) -> f64 {
    let Some(at) = last else { return t };
    if smooth { at + (t - at).min(interval) - interval } else { at }
}

/// The sections a machine with these has.
fn sections_for(gpu: bool, sensors: bool) -> Vec<Section> {
    Section::ALL
        .into_iter()
        .filter(|s| match s {
            Section::Gpu => gpu,
            // (Under app_server: a window of its own to ask.)
            Section::Displays | Section::Inputs => olo_protocol::socket_path().is_some(),
            Section::Sensors => sensors,
            _ => true,
        })
        .collect()
}

/// Whether `sources` have a GPU's, and a sensor's or the battery's.
fn has_gpu_and_sensors<'a>(sources: impl IntoIterator<Item = &'a Source>) -> (bool, bool) {
    sources.into_iter().fold((false, false), |(gpu, sensors), s| (gpu || s.key == "gpu-busy", sensors || s.group == sample::Group::Sensors || s.key == "battery"))
}

/// The menu bar: the main window's, or an inspector's (`inspected`),
/// its Process menu for `ids` (those chosen, or the inspected one),
/// whose nice values are `nices` and which are `background` work or not.
pub fn menus(settings: &Settings, sections: &[Section], access: Access, ids: &[Id], nices: &[i32], background: processes::Background, inspected: bool) -> Vec<Menu> {
    let mut interval = Menu::new("Update Interval");
    for (ms, label) in INTERVALS {
        interval = interval.item(label, format!("interval:{ms}")).checked(settings.interval_ms == ms);
    }
    let mut span = Menu::new("Graphs Show");
    for (s, label) in SPANS {
        span = span.item(label, format!("span:{s}")).checked(settings.span == s);
    }
    let mut view = Menu::new("View");
    for s in sections {
        // Each section's key is its own, whichever this machine has.
        view = view.item(s.name(), s.command());
        if let Some(n) = Section::KEYED.iter().position(|x| x == s) {
            view = view.key(&(n + 1).to_string());
        }
        view = view.checked(settings.section == *s);
    }
    let view =
        view.separator().item("Processes as a Tree", "tree").checked(settings.tree).item("Smooth Scrolling Graphs", "smooth").checked(settings.smooth).separator().submenu(span).submenu(interval);
    let any = !ids.is_empty();
    let mut process = Menu::new("Process")
        .item("Inspect", "inspect-process")
        .key("i")
        .enabled(any && !inspected)
        .separator()
        .item("Quit", "quit-process")
        .enabled(any)
        .item("Force Quit…", "force-quit-process")
        .enabled(any);
    if any {
        process = process.separator().submenu(processes::signal_menu(ids)).submenu(processes::priority_menu(ids, nices));
        process = background.item(process);
    }
    let full = match access {
        Access::Full => "Full Access",
        Access::Asking => "Asking for Full Access…",
        Access::Mine => "Get Full Access…",
    };
    vec![
        Menu::new("File")
            // (Its processes' priorities and the supervisor's.)
            .app_items(Some("activity"))
            .item("Add Graph", "add-graph")
            .separator()
            .item(full, "full-access")
            .enabled(access == Access::Mine && settings.can_ask())
            .checked(access == Access::Full)
            .item("Ask for Full Access at Start", "ask-full-access")
            .checked(settings.ask_full_access)
            .close_quit(),
        Menu::new("Edit").item("Find…", "find").key("f"),
        view,
        process,
    ]
}

/// Do `actions` (one for each process chosen) from a window: here when
/// this account may, else by the helper. Those refused for want of
/// access are asked about once, the rest's refusals said once.
fn act_all(route: Route, access: Access, actions: Vec<Action>, cx: &mut WindowCx) {
    if actions.is_empty() || !route.can_act() {
        return;
    }
    if access == Access::Full {
        return route.send(Msg::Act(actions));
    }
    let one = actions.len() == 1;
    let (mut needs, mut other, mut why) = (Vec::new(), Vec::new(), String::new());
    for action in actions {
        match action.run() {
            Ok(()) => {}
            Err(Refusal { needs_access: true, message }) if helper::way() != Way::Off => {
                why = message;
                needs.push(action);
            }
            Err(r) => other.push(r.message),
        }
    }
    route.send(Msg::Acted);
    if let Some(first) = other.first() {
        let message =
            if other.len() == 1 { first.clone() } else { format!("{first} {}", olo_kit::words::count((other.len() - 1) as u64, "(1 more was refused too.)", "({n} more were refused too.)")) };
        alert(&message, cx);
    }
    if !needs.is_empty() {
        let message = if one {
            olo_kit::tr!("{} Activity Monitor can do it once you give it full access, with an administrator’s password.", why)
        } else {
            olo_kit::tr!("{} of them belong to someone else. Activity Monitor can act on those once you give it full access, with an administrator’s password.", needs.len())
        };
        open_alert(cx, "Activity Monitor", "authentication", &message, &["Cancel", "Get Full Access…"], move |choice, _| {
            if *choice == Some(1) {
                route.send(Msg::GetAccess(needs.clone()));
            }
        });
    }
}

/// Quit `ids` (SIGTERM), or force them to (SIGKILL), asked first: one
/// alert naming them all (`names`).
fn quit_processes(route: Route, access: Access, ids: Vec<Id>, names: String, force: bool, cx: &mut WindowCx) {
    if ids.is_empty() {
        return;
    }
    if !force {
        return act_all(route, access, ids.into_iter().map(|process| Action::Signal { process, signal: libc::SIGTERM }).collect(), cx);
    }
    let message = match ids.as_slice() {
        [id] => olo_kit::tr!("Force “{}” ({}) to quit? Any unsaved work in it will be lost.", names, id.pid),
        _ => olo_kit::tr!("Force {} processes to quit ({})? Any unsaved work in them will be lost.", ids.len(), names),
    };
    open_alert(cx, "Activity Monitor", "warning", &message, &["Cancel", "Force Quit"], move |choice, cx| {
        if *choice == Some(1) {
            act_all(route, access, ids.iter().map(|&process| Action::Signal { process, signal: libc::SIGKILL }).collect(), cx);
        }
    });
}

/// Something that couldn't be done, said.
pub fn alert(message: &str, cx: &mut WindowCx) {
    open_alert(cx, "Activity Monitor", "stop", message, &["OK"], |_, _| {});
}

/// What the main window is made with that only it has: who to ask for
/// the displays' frames and the model's account.
struct Pollers {
    frames: mpsc::Sender<FramesAsk>,
    model_ask: mpsc::Sender<bool>,
}

struct Receivers {
    frames: mpsc::Receiver<FramesAsk>,
    model: mpsc::Receiver<bool>,
}

fn pollers() -> (Pollers, Receivers) {
    let (frames, frames_rx) = mpsc::channel();
    let (model_ask, model) = mpsc::channel();
    (Pollers { frames, model_ask }, Receivers { frames: frames_rx, model })
}

/// The process list's filters, and what they were made for: a generation of the
/// processes, in a language.
pub type MadeFacets = ((u64, &'static str), Rc<Vec<olo_kit::search::Facet>>);

/// The main window.
pub struct Activity {
    route: Route,
    browser: Option<Browser>,
    language: &'static str,
    /// Keep the widest row in this language so fluctuating readings don't
    /// move the graphs back and forth.
    sidebar_width: f32,
    pub settings: Settings,
    control: sample::Control,
    pub sources: Vec<Source>,
    /// Keep the original labels when switching back from a translation.
    source_names: Vec<String>,
    /// Each source's samples, (time, value), oldest first.
    pub history: Vec<Rc<VecDeque<(f64, f64)>>>,
    by_key: HashMap<String, usize>,
    /// Each sampler's source order into ours.
    map_local: Vec<usize>,
    map_helper: Vec<usize>,
    clock: Instant,
    /// When the latest sample came.
    last: Option<f64>,
    pub system: Box<System>,
    pub processes: Vec<Proc>,
    /// Bumped with each new list (for the process list's sorted rows).
    pub generation: u64,
    pub connections: Vec<Connection>,
    pub moments: VecDeque<Moment>,
    /// A time chosen on a graph, to see what was busy then.
    pub drill: Option<f64>,
    pub list: ListModel,
    /// The processes chosen in the table, in its order: what its row
    /// menu, the buttons under it and the Process menu act on.
    pub selected: Vec<Id>,
    pub collapsed: HashSet<Id>,
    /// Carry the selection and folds across a reload until the first
    /// process list can confirm which processes are still running.
    saved_processes: Option<String>,
    pub rows_cache: processes::RowsCache,
    /// The process list's filters, for the processes of a generation, in a language.
    pub facets: Option<MadeFacets>,
    pub reveal_selected: bool,
    pub search: Child<SearchField>,
    pub connections_list: ListModel,
    pub connections_search: Child<TextField>,
    pub uid: u32,
    pub hz: f64,
    pub access: Access,
    pub tunables_list: ListModel,
    /// What the supervisor is doing, as it published it.
    pub supervisor: olo_protocol::performance::SupervisorState,
    /// The names on the Background list.
    pub background: Arc<Vec<String>>,
    /// How each display keeps up (the Displays section), as app_server
    /// last said, and whether it captures drops.
    pub displays: Vec<olo_protocol::DisplayFrames>,
    pub frames_capture: bool,
    pub pointer_health: olo_protocol::PointerHealth,
    /// The touchpad's reports and the palm model (the Touchpad card).
    pub touch_health: olo_protocol::TouchHealth,
    /// The palm model's judging, live (`palms`), and its watch.
    pub palm_stats: Option<palms::PalmStats>,
    palm_watch: palms::Watch,
    /// Clicks, scrolls, gestures and keys in the last minute.
    pub inputs: olo_protocol::InputActivity,
    /// The frames' figures over time, by key ("pointer.hz",
    /// "display.NAME.fps", …), as each `Request::Frames` answer comes;
    /// the model's too ("ai.p50", …).
    pub frame_history: HashMap<String, Rc<VecDeque<(f64, f64)>>>,
    frames: mpsc::Sender<FramesAsk>,
    /// brush's suggestions: on or not, and olo-complete's account (the
    /// AI section), as `model_poller` last heard.
    pub model_on: bool,
    /// The model has been asked after (until then its row says nothing,
    /// not "Off").
    pub model_known: bool,
    pub model: Option<Box<olo_complete::protocol::Stats>>,
    model_ask: mpsc::Sender<bool>,
    /// How often the processor had been throttled for heat at each
    /// sample (`Cooling::throttled`), and at the first: for how often
    /// lately, and since this window opened. Its rate over time is
    /// `frame_history`'s "cooling.throttled", for the fans' graph.
    throttles: VecDeque<(f64, u64)>,
    throttled_first: Option<u64>,
    /// The sections' scrolling, kept while each shows.
    pub scroll: ScrollHandle,
    /// The dialog setting a tunable, while it's open.
    tune: Option<LocalWindow<Tune>>,
}

impl Activity {
    fn new(shared: Shared, control: sample::Control, sources: [Vec<Source>; 2], pollers: Pollers, cx: &mut Cx<Self>) -> Activity {
        let search = search_field(cx, PROCESS_HINT);
        let text = shared.settings.search.clone();
        search.update(cx, |s, cx| s.set_text(text, cx));
        cx.subscribe(&search, |a: &mut Activity, e: &SearchEvent, cx| {
            if let SearchEvent::Changed = e {
                a.settings.search = a.search.read(cx).text(cx).to_owned();
                a.store();
                cx.invalidate();
            }
        });
        let connections_search = text_field(cx, |f| f.name("Search").hint(CONNECTION_HINT));
        cx.subscribe(&connections_search, |_: &mut Activity, e: &TextFieldEvent, cx| {
            if let TextFieldEvent::Changed = e {
                cx.invalidate();
            }
        });
        let mut a = Activity {
            route: shared.route,
            browser: None,
            language: olo_kit::words::current().code,
            sidebar_width: 0.,
            settings: shared.settings,
            control,
            sources: Vec::new(),
            source_names: Vec::new(),
            history: Vec::new(),
            by_key: HashMap::new(),
            map_local: Vec::new(),
            map_helper: Vec::new(),
            clock: shared.clock,
            last: None,
            system: Box::default(),
            processes: Vec::new(),
            generation: 0,
            connections: Vec::new(),
            moments: VecDeque::new(),
            drill: None,
            // (Several processes may be chosen, and acted on at once.)
            list: ListModel::new(true),
            selected: Vec::new(),
            collapsed: HashSet::new(),
            saved_processes: None,
            rows_cache: Default::default(),
            facets: None,
            reveal_selected: false,
            search,
            connections_list: ListModel::new(false),
            connections_search,
            uid: if shared.route == Route::Example { 1000 } else { uid() },
            // SAFETY: sysconf has no preconditions.
            hz: if shared.route == Route::Example { 100. } else { unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64 },
            access: shared.access,
            tunables_list: ListModel::new(false),
            supervisor: (*shared.supervisor).clone(),
            background: shared.background,
            displays: Vec::new(),
            frames_capture: false,
            pointer_health: Default::default(),
            touch_health: Default::default(),
            palm_stats: None,
            palm_watch: Default::default(),
            inputs: Default::default(),
            frame_history: HashMap::new(),
            frames: pollers.frames,
            model_on: false,
            model_known: false,
            model: None,
            model_ask: pollers.model_ask,
            throttles: VecDeque::new(),
            throttled_first: None,
            scroll: ScrollHandle::new(),
            tune: None,
        };
        // (What the samplers measure, as they said before it opened.)
        let [local, helper] = sources;
        a.take_sources(local, false);
        a.take_sources(helper, true);
        if a.route == Route::Standalone {
            a.wants_changed();
        }
        a
    }

    /// The settings kept (the app keeps them, on a worker, and tells
    /// the inspectors).
    pub fn store(&self) {
        self.route.send(Msg::Settings(Box::new(self.settings.clone())));
    }

    /// The settings kept now (before the process ends or is replaced).
    fn store_now(&self) {
        if self.route == Route::Standalone {
            let _ = olo_kit::store::write(&settings_path(), &serde_json::to_vec_pretty(&self.settings).unwrap_or_default());
        }
    }

    /// Seconds since the app started: samples' times.
    pub fn t(&self) -> f64 {
        self.clock.elapsed().as_secs_f64()
    }

    /// The time graphs show at their right edge now (`graph_now`).
    pub fn now(&self) -> f64 {
        graph_now(self.t(), self.last, self.settings.interval_ms as f64 / 1000.0, self.settings.smooth)
    }

    /// The same as time passes: a moving graph's clock.
    pub fn graph_clock(&self) -> impl Fn() -> f64 + 'static {
        let (clock, last, interval, smooth) = (self.clock, self.last, self.settings.interval_ms as f64 / 1000.0, self.settings.smooth);
        move || graph_now(clock.elapsed().as_secs_f64(), last, interval, smooth)
    }

    /// The time itself, for graphs of what's asked for as it's shown
    /// (the displays' frames, the model's account).
    pub fn time_clock(&self) -> impl Fn() -> f64 + 'static {
        let clock = self.clock;
        move || clock.elapsed().as_secs_f64()
    }

    /// How often the processor was throttled for heat in the last
    /// minute, and since this window opened (None: it doesn't say).
    pub fn throttled_lately(&self) -> Option<(u64, u64)> {
        let (first, &(at, now)) = (self.throttled_first?, self.throttles.back()?);
        let minute_ago = self.throttles.iter().find(|(t, _)| at - t <= 60.0).map_or(now, |(_, n)| *n);
        Some((now.saturating_sub(minute_ago), now.saturating_sub(first)))
    }

    pub fn source(&self, key: &str) -> Option<usize> {
        self.by_key.get(key).copied()
    }

    /// The latest value of source `key`.
    pub fn latest(&self, key: &str) -> Option<f64> {
        self.source(key).and_then(|i| self.history[i].back()).map(|(_, v)| *v).filter(|v| v.is_finite())
    }

    fn take_sources(&mut self, sources: Vec<Source>, from_helper: bool) {
        let mut map = Vec::with_capacity(sources.len());
        for mut s in sources {
            let i = match self.by_key.get(&s.key) {
                Some(&i) => i,
                None => {
                    self.by_key.insert(s.key.clone(), self.sources.len());
                    let name = s.name.clone();
                    s.show_name(&name);
                    self.source_names.push(name);
                    self.sources.push(s);
                    self.history.push(Default::default());
                    self.sources.len() - 1
                }
            };
            map.push(i);
        }
        if from_helper {
            self.map_helper = map;
        } else {
            self.map_local = map;
        }
    }

    /// A sample from whoever measures now (the app passes on no other).
    fn take_sample(&mut self, s: Sample, from_helper: bool, cx: &mut Cx<Self>) {
        let at = self.t();
        let map = if from_helper { &self.map_helper } else { &self.map_local };
        for (i, v) in s.values.iter().enumerate() {
            if let Some(&j) = map.get(i) {
                Rc::make_mut(&mut self.history[j]).push_back((at, *v));
            }
        }
        for h in &mut self.history {
            if h.front().is_some_and(|(t, _)| *t < at - KEEP_SECONDS) {
                let h = Rc::make_mut(h);
                while h.front().is_some_and(|(t, _)| *t < at - KEEP_SECONDS) {
                    h.pop_front();
                }
            }
        }
        self.last = Some(at);
        self.system = s.system;
        if let Some(n) = self.system.cooling.throttled {
            self.throttled_first.get_or_insert(n);
            // How often a second since the last sample.
            if let Some(&(t0, n0)) = self.throttles.back()
                && at > t0
            {
                let q = Rc::make_mut(self.frame_history.entry("cooling.throttled".into()).or_default());
                q.push_back((at, n.saturating_sub(n0) as f64 / (at - t0)));
                while q.front().is_some_and(|(t, _)| at - t > FRAME_HISTORY_SECONDS) {
                    q.pop_front();
                }
            }
            self.throttles.push_back((at, n));
            while self.throttles.front().is_some_and(|(t, _)| at - t > 120.0) {
                self.throttles.pop_front();
            }
        }
        if let Some(list) = s.processes {
            if let Some(saved) = self.saved_processes.take()
                && let Ok((selected, collapsed)) = serde_json::from_str::<(Vec<Id>, HashSet<Id>)>(&saved)
            {
                let live: HashSet<_> = list.iter().map(Proc::id).filter(|id| id.is_known()).collect();
                self.collapsed = collapsed.intersection(&live).copied().collect();
                self.selected = selected.into_iter().filter(|id| live.contains(id)).collect();
                self.reveal_selected = !self.selected.is_empty();
            }
            let top = |f: &dyn Fn(&Proc) -> f64| {
                let mut v: Vec<(Id, String, f64)> = list.iter().map(|p| (p.id(), p.name.clone(), f(p))).filter(|(_, _, x)| *x > 0.0).collect();
                v.sort_by(|a, b| b.2.total_cmp(&a.2));
                v.truncate(8);
                v
            };
            self.moments.push_back(Moment { at, cpu: top(&|p| p.cpu), disk: top(&|p| p.read.unwrap_or(0.0) + p.written.unwrap_or(0.0)) });
            while self.moments.front().is_some_and(|m| m.at < at - KEEP_SECONDS) {
                self.moments.pop_front();
            }
            self.processes = list;
            self.generation += 1;
        }
        if let Some(c) = s.connections {
            self.connections = c;
        }
        cx.invalidate();
    }

    // A custom page can show the touchpad card alongside processes,
    // or show only the pointer and input totals on its Inputs page.
    fn wants_touchpad(&self) -> bool {
        self.layout().map_or_else(|| self.settings.section == Section::Inputs, |layout| layout.find("TouchpadReports").is_some())
    }

    /// Tell whoever measures what to measure.
    pub fn wants_changed(&mut self) {
        let touchpad = self.wants_touchpad();
        if !touchpad {
            self.palm_stats = None;
        }
        if self.example_data() || self.waiting_for_start() {
            return;
        }
        self.control.interval_ms.store(self.settings.interval_ms, Ordering::Relaxed);
        // Processes always (the overview's busiest, and looking back);
        // connections and the GPU's users only while they show.
        self.control.want_processes.store(true, Ordering::Relaxed);
        self.control.want_connections.store(self.wants_section(Section::Network), Ordering::Relaxed);
        // (Processes show each GPU's use too.)
        self.control.want_gpu_clients.store(self.wants_section(Section::Gpu) || self.wants_section(Section::Processes), Ordering::Relaxed);
        let _ = self.frames.send(FramesAsk::Want(self.wants_section(Section::Displays) || self.wants_section(Section::Inputs)));
        // (The pad's touches judged as the filter does, only while shown.)
        let route = self.route;
        self.palm_watch.want(touchpad, move |s| route.send(Msg::Palms(s)));
        let _ = self.model_ask.send(self.wants_section(Section::Ai));
        // (The helper, if it measures, hears of it from the app.)
        route.send(Msg::Wants);
    }

    /// Have app_server log what went into every dropped frame (`on`).
    pub fn set_frames_capture(&mut self, on: bool, cx: &mut Cx<Self>) {
        if !self.route.can_act() {
            return;
        }
        self.frames_capture = on;
        let _ = self.frames.send(FramesAsk::Capture(on));
        cx.invalidate();
    }

    pub fn set_section(&mut self, section: Section, cx: &mut Cx<Self>) {
        self.select_section(section, true, cx);
    }

    fn select_section(&mut self, section: Section, notify: bool, cx: &mut Cx<Self>) {
        if self.settings.section != section {
            self.scroll = ScrollHandle::new();
            if notify && self.browser.is_some() {
                cx.emit(section.name().to_owned());
            }
        }
        self.settings.section = section;
        self.wants_changed();
        self.store();
        cx.invalidate();
    }

    /// Ask for full access (polkit asks for the password).
    pub fn get_full_access(&mut self, _: &mut Cx<Self>) {
        if self.route.can_act() && self.settings.can_ask() {
            self.route.send(Msg::GetAccess(Vec::new()));
        }
    }

    /// Do `action`: here when this account may, else by the helper.
    pub fn act(&mut self, action: Action, cx: &mut Cx<Self>) {
        act_all(self.route, self.access, vec![action], cx);
    }

    pub fn act_all(&mut self, actions: Vec<Action>, cx: &mut Cx<Self>) {
        act_all(self.route, self.access, actions, cx);
    }

    /// The nice values of `ids` (those still running).
    pub fn nices(&self, ids: &[Id]) -> Vec<i32> {
        ids.iter().filter_map(|&id| self.proc(id).map(|p| p.nice)).collect()
    }

    /// Whether `ids` are background work.
    fn background(&self, ids: &[Id]) -> processes::Background {
        let procs: Vec<&Proc> = ids.iter().filter_map(|&id| self.proc(id)).collect();
        processes::Background::of(&procs, self.uid, &self.background, &self.supervisor)
    }

    /// "chrome ×11, olo-fuzz": what `ids` are, by name, most first.
    pub fn names_of(&self, ids: &[Id]) -> String {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for id in ids {
            let name = self.proc(*id).map_or_else(|| id.pid.to_string(), |p| p.name.clone());
            match counts.iter_mut().find(|(n, _)| *n == name) {
                Some((_, c)) => *c += 1,
                None => counts.push((name, 1)),
            }
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1));
        counts.into_iter().map(|(n, c)| if c > 1 { format!("{n} ×{c}") } else { n }).collect::<Vec<_>>().join(", ")
    }

    pub fn proc(&self, id: Id) -> Option<&Proc> {
        self.processes.iter().find(|p| p.id() == id)
    }

    /// The process listed now with the number `pid`.
    fn listed(&self, pid: i32) -> Option<&Proc> {
        self.processes.iter().find(|p| p.pid == pid)
    }

    /// Quit `ids`, or force them to, asked first.
    pub fn quit_processes(&mut self, ids: Vec<Id>, force: bool, cx: &mut Cx<Self>) {
        let names = self.names_of(&ids);
        quit_processes(self.route, self.access, ids, names, force, cx);
    }

    /// Open (or bring forward) the inspector of `process`: the app's to do,
    /// told what's known of the process now.
    pub fn inspect(&mut self, process: Id, cx: &mut Cx<Self>) {
        self.inspect_at(process, 0, cx);
    }

    /// The inspector of `process` at `tab` (the supervisor's findings).
    pub fn inspect_at(&mut self, process: Id, tab: usize, _: &mut Cx<Self>) {
        if self.example_data() {
            self.inspect_example(process, tab);
            return;
        }
        let process = meant(process, self.listed(process.pid));
        let seen = inspector::Seen::of(&self.processes, &self.system, process);
        self.route.send(Msg::Inspect(process, tab, Some(Box::new(seen))));
    }

    /// A dialog to set one of the kernel's tunables.
    pub fn tune(&mut self, name: &str, cx: &mut Cx<Self>) {
        if !self.route.can_act() {
            return;
        }
        if let Some(open) = self.tune.take() {
            open.close(cx);
        }
        let value = self.system.tunables.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).unwrap_or_default();
        let (name, main, route) = (name.to_owned(), cx.messenger(), self.route);
        let options = WindowOptions { fixed: true, ..WindowOptions::new(olo_kit::tr!("Set {}", name), 420.0, 150.0).dialog() };
        self.tune = olo_kit::open_window_here(cx, options, move |cx| Tune::new(name, value, main, route, cx));
    }

    /// A command by name: a menu's, a button's, a row's.
    pub fn run(&mut self, command: &str, cx: &mut Cx<Self>) {
        if self.waiting_for_start() || !self.route.allows(command) {
            return;
        }
        if let Some(rest) = command.strip_prefix("toggle:")
            && let Some((v, key)) = rest.split_once(':')
            && let Ok(v) = v.parse::<usize>()
            && let Some(view) = self.settings.views.get_mut(v)
        {
            match view.iter().position(|k| k == key) {
                Some(i) => {
                    view.remove(i);
                }
                None => view.push(key.to_owned()),
            }
            cx.invalidate();
            return self.store();
        }
        if let Some(v) = command.strip_prefix("remove-graph:").and_then(|v| v.parse::<usize>().ok()) {
            if self.settings.views.len() > 1 && v < self.settings.views.len() {
                self.settings.views.remove(v);
                self.store();
                cx.invalidate();
            }
            return;
        }
        if let Some(ms) = command.strip_prefix("interval:").and_then(|v| v.parse::<u64>().ok()) {
            self.settings.interval_ms = ms;
            self.wants_changed();
            cx.invalidate();
            return self.store();
        }
        if let Some(s) = command.strip_prefix("span:").and_then(|v| v.parse::<u32>().ok()) {
            self.settings.span = s;
            cx.invalidate();
            return self.store();
        }
        if let Some(name) = command.strip_prefix("section:")
            && let Ok(s) = serde_json::from_str::<Section>(&format!("\"{name}\""))
        {
            return self.set_section(s, cx);
        }
        // A process's commands, each for one or several: "signal:IDS:N",
        // "nice:IDS:N", IDS being "12@8812" or "12@8812,40@9000" (a number
        // and when that process started) or, as an agent may say it, "12".
        if let Some(actions) = process_actions(command, |id| meant(id, self.listed(id.pid))) {
            return self.act_all(actions, cx);
        }
        let ids = |after: &str| {
            id_list(command.strip_prefix(after)?)?
                .into_iter()
                .map(|id| {
                    let listed = self.listed(id.pid);
                    if self.example_data() { listed.map(Proc::id).filter(|current| id.start.is_none() || id == *current) } else { Some(meant(id, listed)) }
                })
                .collect::<Option<Vec<Id>>>()
        };
        if let Some(id) = ids("inspect:").and_then(|ids| ids.first().copied()) {
            return self.inspect(id, cx);
        }
        if let Some(change) = processes::BackgroundChange::of_command(command, self.uid, |pid| self.listed(pid), &self.background) {
            let me = cx.messenger();
            return change.save(move |said| {
                me.send(Msg::Said(said));
            });
        }
        if command == "supervisor-preferences" {
            return sections::supervise(sections::Supervise::Preferences);
        }
        if let Some(name) = command.strip_prefix("supervisor-ignore:") {
            return sections::supervise(sections::Supervise::Ignore(name.to_owned()));
        }
        if let Some(ids) = ids("quit:") {
            return self.quit_processes(ids, false, cx);
        }
        if let Some(ids) = ids("force-quit:") {
            return self.quit_processes(ids, true, cx);
        }
        // Copied one a line.
        if let Some(ids) = ids("copy-pid:") {
            let text = ids.iter().map(|id| id.pid.to_string()).collect::<Vec<_>>().join("\n");
            return clipboard::write(ClipboardItem::new_string(text));
        }
        if let Some(ids) = ids("copy-command:") {
            let text = ids.iter().filter_map(|&id| self.proc(id).map(|p| p.command.clone())).collect::<Vec<_>>().join("\n");
            return clipboard::write(ClipboardItem::new_string(text));
        }
        // Each program once, however many of its processes.
        if let Some(ids) = ids("show-program:") {
            let mut shown = Vec::new();
            for id in ids {
                if let Ok(exe) = std::fs::read_link(format!("/proc/{}/exe", id.pid))
                    && Id::now(id.pid) == id
                    && !shown.contains(&exe)
                {
                    let _ = olo_kit::tracker::open(&exe);
                    shown.push(exe);
                }
            }
            return;
        }
        if let Some(path) = command.strip_prefix("open-path:") {
            let _ = olo_kit::tracker::open(std::path::Path::new(path));
            return;
        }
        if let Some(text) = command.strip_prefix("copy-text:") {
            return clipboard::write(ClipboardItem::new_string(text.to_owned()));
        }
        if let Some(name) = command.strip_prefix("tune:") {
            return self.tune(name, cx);
        }
        if let Some(ids) = ids("select:") {
            self.reveal_processes(ids, cx);
            return self.set_section(Section::Processes, cx);
        }
        let in_processes = self.wants_section(Section::Processes);
        let chosen = if in_processes { self.chosen() } else { Vec::new() };
        match command {
            "add-graph" => {
                self.settings.views.push(vec!["cpu".into()]);
                self.set_section(Section::Graphs, cx);
            }
            "quit-process" => self.quit_processes(chosen, false, cx),
            "force-quit-process" => self.quit_processes(chosen, true, cx),
            "inspect-process" => {
                if let Some(&first) = chosen.first() {
                    self.inspect(first, cx);
                }
            }
            "tree" => {
                self.settings.tree = !self.settings.tree;
                self.store();
            }
            "smooth" => {
                self.settings.smooth = !self.settings.smooth;
                self.store();
            }
            "full-access" => self.get_full_access(cx),
            "ask-full-access" => {
                self.settings.ask_full_access = !self.settings.ask_full_access;
                self.store();
            }
            "find" => {
                self.set_section(Section::Processes, cx);
                // (Once it's shown: its field is in the window then.)
                let me = cx.view_ref();
                cx.on_next_frame(move |cx| me.update(cx, |a, cx| a.search.update(cx, |s, cx| s.focus(cx))));
            }
            "close" => cx.close_window(),
            "quit" if self.browser.is_some() => olo_kit::close_all_and_quit(),
            "quit" => {
                self.store_now();
                olo_kit::quit();
            }
            _ => {}
        }
        cx.invalidate();
    }

    fn sections(&self) -> Vec<Section> {
        self.section_list().0
    }

    fn section_list(&self) -> (Vec<Section>, bool) {
        let (gpu, sensors) = has_gpu_and_sensors(&self.sources);
        let mut sections = if self.example_data() { Section::ALL.to_vec() } else { sections_for(gpu, sensors || self.system.cooling.level == olo_system::fans::STUCK) };
        let available = sections.contains(&self.settings.section);
        if let Some(browser) = &self.browser {
            // A saved page can outlive its device. Sending Overview here
            // would put the missing page back on the app’s Back stack.
            if !available {
                sections.push(self.settings.section);
            }
            browser.order(&mut sections);
        }
        (sections, available)
    }

    /// The main window's menu bar.
    pub fn menus(&self) -> Vec<Menu> {
        let chosen = if self.wants_section(Section::Processes) { self.chosen() } else { Vec::new() };
        menus(&self.settings, &self.sections(), self.access, &chosen, &self.nices(&chosen), self.background(&chosen), false)
    }

    /// The sidebar and the space left for the current section.
    fn sidebar(&mut self, sections: &[Section], headings: bool, requested: f32, cx: &mut Cx<Self>) -> (Option<Element>, f32) {
        use olo_kit::widgets::{scroll::SCROLL_BAR, sidebar};
        let viewport = cx.viewport_size();
        let room = f32::from(viewport.width);
        if room < requested + CONTENT_LEAST {
            return (None, room);
        }
        const LABELS: [&str; 3] = ["Activity", "Hardware", "System"];
        let group = |s: &Section| match s {
            Section::Overview | Section::Processes | Section::Supervisor => 0,
            Section::System | Section::Graphs => 2,
            _ => 1,
        };
        // Moving Network ahead of Overview splits Hardware in two.
        // Preserve the requested order as a flat list in that case.
        let groups = || sections.chunk_by(move |a, b| group(a) == group(b));
        let mut seen = [false; LABELS.len()];
        let headings = headings && groups().all(|pages| !std::mem::replace(&mut seen[group(&pages[0])], true));
        let mut rows: Vec<Row> = Vec::new();
        let mut index_of: Vec<Option<Section>> = Vec::new();
        for pages in groups() {
            if headings {
                rows.push(Row::heading(LABELS[group(&pages[0])]));
                index_of.push(None);
            }
            for s in pages {
                let value = sections::sidebar_value(self, *s);
                let row = Row::new(s.icon(), s.name());
                rows.push(if value.is_empty() { row } else { row.value(value) });
                index_of.push(Some(*s));
            }
        }
        // OTalk fixes the width and keeps a reading in the tip if it
        // won't fit. The native sidebar makes room for translated values.
        let side = if self.browser.is_some() {
            requested
        } else {
            self.sidebar_width = self.sidebar_width.max(sidebar::width(&rows));
            let height = f32::from(viewport.height) - m::MENU_BAR_HEIGHT;
            requested.max(self.sidebar_width + if sidebar::height(&rows) > height { SCROLL_BAR } else { 0. })
        };
        let (fits, width) = section_layout(room, side);
        if !fits {
            return (None, width);
        }
        let chosen = index_of.iter().position(|s| *s == Some(self.settings.section)).unwrap_or(usize::from(headings));
        let sidebar = Sidebar::new("activity-sections", rows, chosen)
            .optional_values()
            .on_choose(cx.listener(move |a: &mut Activity, i: &usize, cx| {
                if let Some(Some(s)) = index_of.get(*i) {
                    a.set_section(*s, cx);
                }
            }))
            .build(cx);
        (Some(div().w(px(side)).h_full().flex_shrink_0().child(sidebar)), width)
    }
}

/// A handler that has the main window's view run the command it's
/// handed (a menu's choice).
pub fn runs(me: olo_kit::ViewRef<Activity>) -> impl Fn(&str, &mut WindowCx) + 'static {
    move |command, cx| {
        let command = command.to_owned();
        me.update(cx, move |a, cx| a.run(&command, cx));
    }
}

/// "signal:IDS:N" and "nice:IDS:N" as what they do, in a window where an ID
/// is the process it is `meant` as.
pub fn process_actions(command: &str, meant: impl Fn(Id) -> Id) -> Option<Vec<Action>> {
    let processes = |ids: Vec<Id>| ids.into_iter().map(&meant);
    if let Some(rest) = command.strip_prefix("signal:")
        && let Some((ids, sig)) = rest.split_once(':')
        && let (Some(ids), Ok(signal)) = (id_list(ids), sig.parse())
    {
        return Some(processes(ids).map(|process| Action::Signal { process, signal }).collect());
    }
    if let Some(rest) = command.strip_prefix("nice:")
        && let Some((ids, n)) = rest.split_once(':')
        && let (Some(ids), Ok(nice)) = (id_list(ids), n.parse())
    {
        return Some(processes(ids).map(|process| Action::Nice { process, nice }).collect());
    }
    None
}

impl View for Activity {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        let msg = match msg {
            Msg::ForSession(id, msg) => {
                self.access_changed(cx);
                if self.route != Route::Live(id) {
                    if let Msg::Preferences(Err(message)) = *msg {
                        alert(&message, cx);
                    }
                    return;
                }
                *msg
            }
            other => other,
        };
        match msg {
            Msg::MonitoringApproved(choice) => return self.monitoring_approved(choice, cx),
            Msg::Preferences(settings) => return self.start_embedded(settings, cx),
            Msg::Sources(s, from_helper) => self.take_sources(s, from_helper),
            Msg::Sample(s, from_helper) => return self.take_sample(*s, from_helper, cx),
            Msg::Supervisor(s) => self.supervisor = *s,
            Msg::Background(list) => self.background = list,
            Msg::Palms(report) => {
                if !self.wants_touchpad() || !self.palm_watch.accepts(&report) {
                    return;
                }
                self.palm_stats.get_or_insert_default().add(report);
            }
            Msg::Frames(displays, capture, pointer, touch, inputs) => {
                // (Asked for the sidebar's rows alone while another
                // section shows: drawn again only if a row's figure
                // changed. Each asking drew the whole window again, 6%
                // more work with nothing to show for it.)
                let rows = |a: &Activity| (sections::sidebar_value(a, Section::Displays), sections::sidebar_value(a, Section::Inputs));
                let (shown, before) = (self.wants_section(Section::Displays) || self.wants_section(Section::Inputs), rows(self));
                // Each figure kept over time, for the sections' graphs.
                let t = self.t();
                let mut keep = |key: String, v: f64| {
                    let q = Rc::make_mut(self.frame_history.entry(key).or_default());
                    q.push_back((t, v));
                    while q.front().is_some_and(|(at, _)| t - at > FRAME_HISTORY_SECONDS) {
                        q.pop_front();
                    }
                };
                keep("pointer.hz".into(), pointer.reports_second as f64);
                keep("touch.reports".into(), touch.reports_second as f64);
                // A measured zero is valid. With no reports, both latency lines have a gap.
                let latency = |us: u64| if touch.reports_minute == 0 { f64::NAN } else { us as f64 / 1000.0 };
                keep("touch.p50".into(), latency(touch.latency_p50_us));
                keep("touch.p99".into(), latency(touch.latency_p99_us));
                keep("inputs.clicks".into(), inputs.clicks_minute as f64);
                keep("inputs.scrolls".into(), inputs.scrolls_minute as f64);
                keep("inputs.gestures".into(), inputs.gestures_minute as f64);
                keep("inputs.keys".into(), inputs.keys_minute as f64);
                for d in &displays {
                    keep(format!("display.{}.fps", d.output), d.fps);
                    keep(format!("display.{}.late", d.output), d.late_minute as f64);
                    keep(format!("display.{}.p95", d.output), d.render_p95_us as f64 / 1000.0);
                }
                self.displays = displays;
                self.frames_capture = capture;
                self.pointer_health = pointer;
                self.touch_health = touch;
                self.inputs = inputs;
                if !shown && rows(self) == before {
                    return;
                }
            }
            Msg::Model(on, stats) => {
                if let Some(s) = stats.as_ref().filter(|s| s.latency_count > 0) {
                    let t = self.t();
                    for (key, v) in [("ai.p50", s.latency_p50_us), ("ai.p95", s.latency_p95_us), ("ai.worst", s.latency_worst_us)] {
                        let q = Rc::make_mut(self.frame_history.entry(key.into()).or_default());
                        q.push_back((t, v as f64 / 1000.0));
                        while q.front().is_some_and(|(at, _)| t - at > FRAME_HISTORY_SECONDS) {
                            q.pop_front();
                        }
                    }
                }
                // (Nothing new: nothing to draw; nor, while another
                // section shows, when its row's figure is as it was.)
                if self.model_known && self.model_on == on && self.model == stats {
                    return;
                }
                let before = self.model_known.then(|| sections::sidebar_value(self, Section::Ai));
                self.model_known = true;
                self.model_on = on;
                self.model = stats;
                if !self.wants_section(Section::Ai) && before.as_deref() == Some(sections::sidebar_value(self, Section::Ai).as_str()) {
                    return;
                }
            }
            Msg::Access(access) => self.access = access,
            Msg::Alert(message) => alert(&message, cx),
            Msg::Said(said) => said.show(cx),
            Msg::Command(command) => return self.run(&command, cx),
            Msg::Do(actions) => self.act_all(actions, cx),
            _ => return,
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.browser.is_some() {
            return self.otalk_command(command, cx);
        }
        self.run(command, cx);
        true
    }

    /// The main window closed: the app ends, its inspectors with it,
    /// its settings kept first.
    fn window_closing(&mut self, _: &mut Cx<Self>) {
        if self.route == Route::Standalone {
            self.store_now();
            olo_kit::quit();
        }
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        if self.browser.is_some() {
            return None;
        }
        self.store_now();
        self.saved_processes.clone().or_else(|| serde_json::to_string(&(&self.selected, &self.collapsed)).ok())
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if let Some(start) = self.start_panel(cx) {
            return start;
        }
        let language = olo_kit::words::current().code;
        if self.language != language {
            self.language = language;
            if self.route == Route::Standalone {
                cx.set_window_title(olo_kit::words::tr("Activity Monitor"));
            } else if self.example_data() {
                example::translate_devices(&mut self.system);
            }
            self.sidebar_width = 0.;
            for (source, original) in self.sources.iter_mut().zip(&self.source_names) {
                source.show_name(original);
            }
            self.search.update(cx, |s, cx| {
                s.field().update(cx, |f, cx| {
                    f.set_name(PROCESS_HINT, cx);
                    f.set_hint(PROCESS_HINT, cx);
                });
            });
            self.connections_search.update(cx, |f, cx| {
                f.set_name("Search", cx);
                f.set_hint(CONNECTION_HINT, cx);
            });
        }
        let (sections, available) = self.section_list();
        if !available && self.browser.is_none() {
            self.settings.section = Section::Overview;
        }
        let room = f32::from(cx.viewport_size().width);
        let navigation = self.layout().and_then(|p| p.find("MonitorNavigation"));
        let show_navigation = self.layout().is_none() || navigation.is_some();
        let headings = navigation.is_none_or(|p| monitor::enabled(p, "headings"));
        let side = navigation.and_then(|n| n.number("width")).unwrap_or(SIDEBAR_WIDTH);
        let (sidebar, width) = if show_navigation { self.sidebar(&sections, headings, side, cx) } else { (None, room) };
        let chooser = show_navigation && sidebar.is_none();
        // A quiet pad sends no event when its oldest sample turns a
        // minute old. Schedule the next change for either card layout.
        if let Some(stats) = &mut self.palm_stats
            && let Some(at) = stats.expire(std::time::Instant::now())
        {
            olo_kit::holds_until(at);
        }

        let mut pane = div().flex_1().min_h_0();
        let content = if self.sources.is_empty() {
            div().into_any_element()
        } else if !available && self.browser.is_some() {
            olo_kit::widgets::EmptyState::new("Page unavailable").into_element()
        } else if self.wants_section(Section::Processes) {
            // Only the search field, list and actions need a window inset.
            // In a narrow window the section menu supplies the space above.
            pane = pane.px(px(m::WINDOW_INSET)).pb(px(m::WINDOW_INSET));
            if !chooser {
                pane = pane.pt(px(m::SPACING));
            }
            processes::view(self, width - 2.0 * m::WINDOW_INSET, cx)
        } else {
            sections::view(self, self.settings.section, width, chooser, cx)
        };
        // Build the Process menu after the list has updated its selection.
        let bar = self.browser.is_none().then(|| MenuBar::of(self, cx, |v, _| v.menus()));
        let mut row = div().flex_1().min_h_0().flex().flex_row();
        let mut column = div().flex_1().min_w_0().h_full().flex().flex_col();
        if let Some(sidebar) = sidebar {
            row = row.child(sidebar);
        } else if chooser {
            let names = sections.iter().map(|s| s.name().into()).collect::<Vec<_>>();
            let at = sections.iter().position(|s| *s == self.settings.section).unwrap_or(0);
            let chooser = MenuField::new("activity-section", names, at).name("Section").on_change(cx.listener(move |a: &mut Activity, i: &usize, cx| {
                if let Some(s) = sections.get(*i) {
                    a.set_section(*s, cx);
                }
            }));
            column = column.child(div().flex().flex_shrink_0().px(px(m::WINDOW_INSET)).py(px(m::SPACING)).child(chooser));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(olo_kit::style::c(olo_kit::theme::palette().panel_background))
            .children(bar)
            .children(self.example_label())
            .child(row.child(column.child(pane.child(content))))
            .into_any_element()
    }
}

/// The dialog setting one of the kernel's tunables.
struct Tune {
    route: Route,
    name: String,
    field: Child<TextField>,
    /// The main window, which does it.
    main: olo_kit::Messenger<Msg>,
    focus: FocusHandle,
}

enum TuneMsg {
    Cancel,
    Set,
}

impl Tune {
    fn new(name: String, value: String, main: olo_kit::Messenger<Msg>, route: Route, cx: &mut Cx<Self>) -> Tune {
        let field = text_field(cx, |f| f.name("Value").hint("A value").with_text(value));
        field.update(cx, |f, cx| f.select_all_text(cx));
        // (Set only once there's a value.)
        cx.subscribe(&field, |_: &mut Tune, _: &TextFieldEvent, cx| cx.invalidate());
        field.focus(cx);
        Tune { route, name, field, main, focus: FocusHandle::new() }
    }

    fn done(&mut self, set: bool, cx: &mut Cx<Self>) {
        let value = self.field.read(cx).text().trim().to_owned();
        if set && value.is_empty() {
            return;
        }
        if set {
            self.main.send(self.route.for_session(Msg::Do(vec![Action::Sysctl { name: self.name.clone(), value }])));
        }
        cx.close_window();
    }
}

impl View for Tune {
    type Message = TuneMsg;

    fn message(&mut self, msg: TuneMsg, cx: &mut Cx<Self>) {
        self.done(matches!(msg, TuneMsg::Set), cx);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let about = sample::tunable_description(&self.name);
        let ready = !self.field.read(cx).text().trim().is_empty();
        self.focus.focus_if_none(cx);
        div()
            .size_full()
            .track_focus(&self.focus)
            // Return and Escape, whatever has the keyboard.
            .on_key_down(cx.listener(|t: &mut Tune, e: &KeyDownEvent, cx| {
                if e.keystroke.modifiers.modified() {
                    return;
                }
                match e.keystroke.key.as_str() {
                    "escape" => t.done(false, cx),
                    "enter" => t.done(true, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                AlertFrame::new("system").child(paragraph(about.to_owned())).child(div().mt(px(m::SPACING)).child(TextControl::new(cx, &self.field).label("Value:"))).child(div().flex_1()).child(
                    button_row()
                        .child(Button::new("Cancel").on_click(cx.msg_with(|_: &ClickEvent| TuneMsg::Cancel)))
                        .child(Button::new("Set").default(true).enabled(ready).on_click(cx.msg_with(|_: &ClickEvent| TuneMsg::Set))),
                ),
            )
            .into_any_element()
    }
}

/// The app's looper: who measures, what this app may do, and its
/// windows, each told what it shows.
struct Hub {
    main: Option<WindowHandle<Activity>>,
    attached: Option<hosted::MonitorTarget>,
    _watching: Arc<std::sync::OnceLock<Option<olo_kit::watch::Watch>>>,
    /// What the main window is made with, until it is (it's made once:
    /// the app ends when it closes).
    pollers: Option<Pollers>,
    /// Each inspector open: its process and window.
    inspectors: Vec<(Id, WindowHandle<inspector::Inspector>)>,
    shared: Shared,
    control: sample::Control,
    /// What each sampler measures (here, the helper), as it said.
    sources: [Vec<Source>; 2],
    helper: Option<Helper>,
    /// Actions to do once full access comes.
    after_access: Vec<Action>,
    next_action: u64,
    inspect_tx: mpsc::Sender<Id>,
}

impl Hub {
    fn start(shared: Shared, control: sample::Control, receivers: Receivers) -> Self {
        let route = shared.route;
        // (Processes always: the overview's busiest, and inspectors'.)
        control.want_processes.store(true, Ordering::Relaxed);
        sample::start(control.clone(), move |s| route.send(Msg::Sources(s, false)), move |s| route.send(Msg::Sample(Box::new(s), false)));
        // How the displays keep up, asked while the Displays section shows.
        std::thread::Builder::new().name("activity-frames".into()).spawn(move || frames_poller(move |m| route.send(m), receivers.frames)).expect("spawn");
        // How the command model does, asked while the AI section shows.
        std::thread::Builder::new().name("activity-model".into()).spawn(move || model_poller(move |m| route.send(m), receivers.model)).expect("spawn");
        // Inspectors' details, read off the UI thread.
        let (inspect_tx, inspect_rx) = mpsc::channel::<Id>();
        std::thread::Builder::new()
            .name("activity-inspect".into())
            .spawn(move || {
                while let Ok(process) = inspect_rx.recv() {
                    // Asked for several times while busy: once will do.
                    let mut asked = vec![process];
                    asked.extend(inspect_rx.try_iter());
                    asked.sort_unstable();
                    asked.dedup();
                    for process in asked {
                        route.send(Msg::Details(process, details::read_details(process).map(Box::new)));
                    }
                }
            })
            .expect("the inspect thread");
        // The supervisor's work as it publishes it, and the Background list
        // as whoever changes it saves it. (One that can't be read leaves
        // the list as it was.)
        let watching = Arc::new(std::sync::OnceLock::new());
        let holder = watching.clone();
        std::thread::spawn(move || {
            use olo_protocol::performance::{PerformanceSettings, SupervisorState};
            let (state, list) = (SupervisorState::path(), PerformanceSettings::path());
            let watch = olo_kit::watch::follow([state.clone(), list.clone()], move |changed| {
                if changed.contains(&state) {
                    route.send(Msg::Supervisor(Box::new(SupervisorState::load())));
                }
                if changed.contains(&list)
                    && let Ok(s) = PerformanceSettings::read_from(&list)
                {
                    route.send(Msg::Background(Arc::new(s.background)));
                }
            });
            let _ = holder.set(watch);
        });
        Hub {
            main: None,
            pollers: None,
            attached: None,
            _watching: watching,
            inspectors: Vec::new(),
            shared,
            control,
            sources: Default::default(),
            helper: None,
            after_access: Vec::new(),
            next_action: 0,
            inspect_tx,
        }
    }

    /// The main window: opened, or brought forward.
    fn open_main(&mut self) {
        if olo_kit::raise(self.main.as_ref()) {
            return;
        }
        let Some(pollers) = self.pollers.take() else {
            return;
        };
        let (shared, control, sources) = (self.shared.clone(), self.control.clone(), self.sources.clone());
        let options = WindowOptions::new("Activity Monitor", 900.0, 620.0).min_size(MIN_WIDTH, MIN_HEIGHT).keep_size("main");
        let saved = olo_kit::restored_state();
        self.main = Some(olo_kit::open_window(options, move |cx| {
            let mut activity = Activity::new(shared, control, sources, pollers, cx);
            activity.saved_processes = saved;
            activity
        }));
    }

    fn to_main(&self, msg: Msg) {
        if let Some(part) = &self.attached {
            part.view.send(self.shared.route.for_session(msg));
        } else if let Some(main) = &self.main {
            main.messenger().send(msg);
        }
    }

    /// The inspectors told what every window knows, again.
    fn tell_inspectors(&mut self) {
        self.inspectors.retain(|(_, w)| w.is_open());
        for (_, w) in &self.inspectors {
            w.messenger().send(inspector::Msg::Shared(Box::new(self.shared.clone())));
        }
    }

    fn inspected(&self) -> HashSet<Id> {
        self.inspectors.iter().map(|(process, _)| *process).collect()
    }

    fn full(&self) -> bool {
        self.shared.access == Access::Full
    }

    fn request_details(&self, process: Id) {
        // (Its inspector says that it has quit, and not what the next
        // process with its number is like.)
        if process.start.is_none() {
            return;
        }
        match &self.helper {
            Some(h) if self.full() => h.send(&ToHelper::Inspect { process }),
            _ => {
                let _ = self.inspect_tx.send(process);
            }
        }
    }

    fn refresh_soon(&self) {
        for process in self.inspected() {
            self.request_details(process);
        }
    }

    /// Something that couldn't be done, said by whichever window is open.
    fn alert(&self, message: String) {
        if self.attached.is_some() {
            return self.to_main(Msg::Alert(message));
        }
        match (&self.main, self.inspectors.first()) {
            (Some(main), _) => {
                main.messenger().send(Msg::Alert(message));
            }
            (None, Some((_, w))) => {
                w.messenger().send(inspector::Msg::Alert(message));
            }
            _ => {}
        }
    }

    fn set_access(&mut self, access: Access) {
        self.shared.access = access;
        self.to_main(Msg::Access(access));
        self.tell_inspectors();
    }

    /// Ask for full access (polkit asks for the password).
    fn get_full_access(&mut self) {
        if self.helper.is_some() {
            return;
        }
        let route = self.shared.route;
        if self.attached.is_some() {
            if self.shared.access != Access::Asking {
                self.set_access(Access::Asking);
                route.request_helper(self.control.stopped.clone());
            }
            return;
        }
        match Helper::start(helper::way(), move |m| route.send(Msg::Helper(m))) {
            Ok(h) => {
                self.helper = Some(h);
                self.set_access(Access::Asking);
            }
            Err(e) => self.alert(olo_kit::tr!("Full access couldn’t be asked for. {}", e)),
        }
    }

    fn act(&mut self, actions: Vec<Action>) {
        let Some(h) = self.helper.as_ref().filter(|_| self.shared.access == Access::Full) else {
            return;
        };
        for action in actions {
            self.next_action += 1;
            h.send(&ToHelper::Act { id: self.next_action, action });
        }
    }

    /// Open (or bring forward) the inspector of `process` at `tab`.
    fn inspect(&mut self, process: Id, tab: usize, seen: Option<Box<inspector::Seen>>) {
        self.inspectors.retain(|(_, w)| w.is_open());
        // (A number that no process has now: the one that had it.)
        let same = |p: Id| p == process || process.start.is_none() && p.pid == process.pid;
        if let Some((_, w)) = self.inspectors.iter().find(|(p, _)| same(*p)) {
            if tab > 0 {
                w.messenger().send(inspector::Msg::Tab(tab));
            }
            olo_kit::raise(Some(w));
            return;
        }
        // (Before the first sample, its name as the kernel has it.)
        let name = seen
            .as_ref()
            .and_then(|s| s.proc.as_ref().map(|p| p.name.clone()))
            .or_else(|| olo_protocol::program::called(process.pid).ok().flatten().filter(|(_, start)| process.start == Some(*start)).map(|(name, _)| name))
            .unwrap_or_else(|| process.pid.to_string());
        let shared = self.shared.clone();
        let width = olo_kit::widgets::tabs_width(&inspector::TABS) + 2.0 * m::WINDOW_INSET;
        let options = WindowOptions::new(format!("{name} ({})", process.pid), width.max(620.0), 520.0).min_size(MIN_WIDTH, MIN_HEIGHT).keep_size("inspector");
        let window = olo_kit::open_window(options, move |cx| inspector::Inspector::new(process, name, tab, shared, seen.map(|s| *s), cx));
        self.inspectors.push((process, window));
        self.request_details(process);
    }

    fn take_sources(&mut self, sources: Vec<Source>, from_helper: bool) {
        self.sources[from_helper as usize] = sources.clone();
        let (gpu, sensors) = has_gpu_and_sensors(self.sources.iter().flatten());
        let sections = sections_for(gpu, sensors);
        if sections != self.shared.sections {
            self.shared.sections = sections;
            self.tell_inspectors();
        }
        self.to_main(Msg::Sources(sources, from_helper));
    }

    fn take_sample(&mut self, s: Box<Sample>, from_helper: bool) {
        // A sample from whoever isn't measuring now (one in flight as the
        // helper came or went) is dropped.
        if from_helper != self.full() {
            return;
        }
        self.inspectors.retain(|(_, w)| w.is_open());
        if let Some(list) = &s.processes {
            for (process, w) in &self.inspectors {
                w.messenger().send(inspector::Msg::Seen(Box::new(inspector::Seen::of(list, &s.system, *process))));
            }
        }
        self.refresh_soon();
        self.to_main(Msg::Sample(s, from_helper));
    }

    fn take_details(&self, process: Id, details: Result<Box<Details>, String>) {
        if let Some((_, w)) = self.inspectors.iter().find(|(p, _)| *p == process) {
            w.messenger().send(inspector::Msg::Details(details));
        }
    }

    fn heard(&mut self, m: Option<FromHelper>) {
        match m {
            Some(FromHelper::Ready) => {
                self.control.paused.store(true, Ordering::Relaxed);
                self.set_access(Access::Full);
                if let Some(h) = &self.helper {
                    h.send(&ToHelper::Wants(self.control.wants()));
                }
                let after = std::mem::take(&mut self.after_access);
                self.act(after);
                self.refresh_soon();
            }
            Some(FromHelper::Sources(s)) => self.take_sources(s, true),
            Some(FromHelper::Sample(s)) => self.take_sample(s, true),
            Some(FromHelper::Details { process, details }) => self.take_details(process, details),
            Some(FromHelper::Done { id, result }) => {
                if let Err(r) = result {
                    self.alert(r.message);
                }
                // A rejected Inspect request mustn't prompt the same request again.
                if id != helper::NO_ID {
                    self.refresh_soon();
                }
            }
            // Refused (the password dialog was cancelled) or gone.
            None => {
                self.after_access.clear();
                self.helper = None;
                self.control.paused.store(false, Ordering::Relaxed);
                self.set_access(Access::Mine);
            }
        }
    }

    /// The settings changed: kept (on a worker), and the inspectors told
    /// if it's something of theirs.
    fn settings_changed(&mut self, settings: Settings) {
        let theirs = |s: &Settings| (s.interval_ms, s.span, s.smooth, s.section, s.tree, s.ask_full_access);
        let tell = theirs(&settings) != theirs(&self.shared.settings);
        self.shared.settings = settings;
        let path = if self.attached.is_some() { hosted::preferences() } else { settings_path() };
        olo_kit::store::save(path, &self.shared.settings);
        if tell {
            self.tell_inspectors();
        }
    }

    /// A command from an inspector's menus that isn't about its process:
    /// the main window's, opened for it unless it only sets something.
    fn command(&mut self, command: String) {
        if self.attached.is_some() || self.main.as_ref().is_some_and(|m| m.is_open()) {
            return self.to_main(Msg::Command(command));
        }
        let mut settings = self.shared.settings.clone();
        if let Some(ms) = command.strip_prefix("interval:").and_then(|v| v.parse::<u64>().ok()) {
            settings.interval_ms = ms;
            self.control.interval_ms.store(ms, Ordering::Relaxed);
            self.wants_changed();
        } else if let Some(s) = command.strip_prefix("span:").and_then(|v| v.parse::<u32>().ok()) {
            settings.span = s;
        } else {
            match command.as_str() {
                "tree" => settings.tree = !settings.tree,
                "smooth" => settings.smooth = !settings.smooth,
                "ask-full-access" => settings.ask_full_access = !settings.ask_full_access,
                "quit" => return olo_kit::quit(),
                _ => {
                    self.open_main();
                    return self.to_main(Msg::Command(command));
                }
            }
        }
        self.settings_changed(settings);
    }

    /// Whoever measures hears what to measure (the sampler here reads
    /// `control` itself).
    fn wants_changed(&self) {
        if let Some(h) = self.helper.as_ref().filter(|_| self.full()) {
            h.send(&ToHelper::Wants(self.control.wants()));
        }
    }

    /// `--section NAME`: that section; `--inspect PID`: that process's
    /// inspector, at what the supervisor found, `--started TICKS` saying
    /// which process is meant should the number be used again.
    fn follow_args(&mut self, args: &[String]) {
        let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1));
        // (Asked for a process: its inspector alone, in front.)
        let process = to_inspect(args);
        if process.is_none() {
            self.open_main();
        }
        if let Some(name) = after("--section")
            && let Some(s) = Section::ALL.into_iter().find(|s| s.name().eq_ignore_ascii_case(name))
        {
            self.command(s.command());
        }
        // (From the supervisor: at what it found.)
        if let Some(process) = process {
            self.inspect(meant(process, None), inspector::SUPERVISOR_TAB, None);
        }
    }

    fn message(&mut self, message: Box<dyn std::any::Any + Send>) {
        let message = match message.downcast::<Launch>() {
            Ok(launch) => return self.follow_args(&launch.args),
            Err(other) => other,
        };
        let Ok(msg) = message.downcast::<Msg>() else {
            return;
        };
        self.receive(*msg);
    }

    fn receive(&mut self, msg: Msg) {
        match msg {
            Msg::Sources(s, from_helper) => self.take_sources(s, from_helper),
            Msg::Sample(s, from_helper) => self.take_sample(s, from_helper),
            Msg::Details(process, d) => {
                // Full access answers for inspectors now.
                if !self.full() {
                    self.take_details(process, d);
                }
            }
            Msg::Helper(m) => self.heard(m),
            Msg::Supervisor(s) => {
                self.shared.supervisor = Arc::new((*s).clone());
                self.tell_inspectors();
                self.to_main(Msg::Supervisor(s));
            }
            Msg::Background(list) => {
                self.shared.background = list.clone();
                self.tell_inspectors();
                self.to_main(Msg::Background(list));
            }
            Msg::Settings(s) => self.settings_changed(*s),
            Msg::Wants => self.wants_changed(),
            Msg::Act(actions) => self.act(actions),
            Msg::Acted => self.refresh_soon(),
            Msg::GetAccess(actions) => {
                self.after_access.extend(actions);
                self.get_full_access();
            }
            Msg::Inspect(process, tab, seen) => self.inspect(process, tab, seen),
            Msg::InspectorClosed(process) => self.inspectors.retain(|(p, w)| *p != process && w.is_open()),
            Msg::Command(command) => self.command(command),
            // (The pollers', which only the main window shows.)
            msg @ (Msg::Frames(..) | Msg::Model(..) | Msg::Palms(..)) => self.to_main(msg),
            Msg::Alert(message) => self.alert(message),
            Msg::ForSession(..) | Msg::MonitoringApproved(_) | Msg::Preferences(_) | Msg::Access(_) | Msg::Do(_) | Msg::Said(_) => {}
        }
    }
}

/// Start the standalone Activity Monitor.
pub fn run() {
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--helper") {
        helper::serve();
    }
    if instance::forward(APP_ID, &args) {
        return;
    }
    olo_kit::run(APP_ID, move |app| {
        instance::listen(APP_ID, olo_kit::proxy());
        let settings: Settings = olo_kit::store::load::<Settings>(&settings_path()).map(Settings::migrate).unwrap_or_default();
        let ask = settings.ask_full_access;
        let control = sample::Control::new(settings.interval_ms);
        let (pollers, receivers) = pollers();
        let mut hub = Hub::start(Shared::new(settings, Route::Standalone), control, receivers);
        hub.pollers = Some(pollers);
        // Started to show a process (the supervisor's alert), or a section.
        hub.follow_args(&args);
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if ask && !root && helper::way() != Way::Off {
            hub.get_full_access();
        }
        olo_kit::message_handler(app, move |message, _| hub.message(message));
    });
}

/// The process whose inspector `args` ask for (`--inspect PID`, and
/// `--started TICKS` with it). None too where either isn't one: a start that
/// can't be read doesn't make it whatever process has the number.
fn to_inspect(args: &[String]) -> Option<Id> {
    let after = |flag: &str| args.iter().position(|a| a == flag).map(|i| args.get(i + 1).map_or("", String::as_str));
    let id: Id = after("--inspect")?.parse().ok()?;
    match after("--started") {
        Some(start) => Some(Id::new(id.pid, start.parse().ok()?)).filter(|id| id.is_known()),
        None => Some(id),
    }
}

/// "12@8812" or "12@8812,40@9000", or numbers alone: the processes a
/// command is for (None: not one).
pub fn id_list(text: &str) -> Option<Vec<Id>> {
    text.split(',').map(|id| id.parse().ok()).collect()
}

/// The process `id` means. One named by its number alone, as an agent may
/// name it, is the process `listed` by that, or else the one that has it now.
fn meant(id: Id, listed: Option<&Proc>) -> Id {
    if id.start.is_some() { id } else { listed.map_or_else(|| Id::now(id.pid), Proc::id) }
}

/// Which process a command is for.
#[cfg(test)]
mod command_tests {
    use olo_kit::MenuItem;

    use super::*;

    fn processes(command: &str, listed: &[Proc]) -> Option<Vec<Id>> {
        let actions = process_actions(command, |id| meant(id, listed.iter().find(|p| p.pid == id.pid)))?;
        Some(actions.into_iter().map(|a| if let Action::Signal { process, .. } | Action::Nice { process, .. } = a { process } else { unreachable!() }).collect())
    }

    /// The processes a menu was shown for end while it is open, and others
    /// have their numbers when an item is chosen: it is still for the first.
    #[test]
    fn a_menu_acts_on_what_it_was_shown_for() {
        let shown = [Id::new(12, 7), Id::new(40, 9)];
        let others = shown.map(|id| background_tests::process(id.pid, 1000, "another", "/usr/bin/another", &[]));
        let others = others.map(|p| Proc { start: 5000, ..p });
        let bar = menus(&Settings::default(), &[], Access::Mine, &shown, &[0, 0], processes::Background::default(), false);
        let process = bar.into_iter().find(|m| m.title == "Process").unwrap();
        let mut seen = 0;
        for menu in process.items.into_iter().filter_map(|i| if let MenuItem::Submenu(menu) = i { Some(menu) } else { None }) {
            for item in menu.items {
                let MenuItem::Action(item) = item else {
                    continue;
                };
                assert_eq!(processes(&item.command, &others).as_deref(), Some(&shown[..]), "{}", item.command);
                seen += 1;
            }
        }
        assert!(seen > processes::PRIORITIES.len(), "Send Signal and Priority have items");
    }

    /// An agent may say a number alone: the process the window lists by it.
    /// 0 and less are no process: `kill` would take them for whole groups,
    /// and -1 for everything this account runs.
    #[test]
    fn a_number_alone_is_the_process_listed() {
        let listed = [12, 40].map(|pid| background_tests::process(pid, 1000, "shown", "/usr/bin/shown", &[]));
        assert_eq!(processes("signal:12,40:15", &listed), Some(vec![Id::new(12, 7), Id::new(40, 7)]));
        for ids in ["-1", "0", "12,-40", "12,x", "12@0", ""] {
            assert_eq!(processes(&format!("signal:{ids}:9"), &listed), None, "{ids}");
        }
    }

    /// What the supervisor and Deskbar's gauge start this with. A start that
    /// can't be read asks for no process: it isn't left out, which would show
    /// whatever has the number by now.
    #[test]
    fn a_start_that_cant_be_read_is_no_other_process() {
        let asked = |args: &str| to_inspect(&args.split(' ').map(str::to_owned).collect::<Vec<_>>());
        assert_eq!(asked("--inspect 12 --started 8812"), Some(Id::new(12, 8812)));
        assert_eq!(asked("--inspect 12"), Some(Id { pid: 12, start: None }));
        for args in ["--inspect 12 --started x", "--inspect 12 --started -1", "--inspect 12 --started 0", "--inspect 12 --started", "--inspect x", "--section CPU"] {
            assert_eq!(asked(args), None, "{args}");
        }
    }
}

/// **Background** in the Process menu and a row's: what it says of each
/// kind of process, and what choosing it does to the list.
#[cfg(test)]
mod background_tests {
    use olo_kit::MenuItem;
    use olo_protocol::{
        performance::{Lowered, PerformanceSettings, SupervisorState},
        program::Program,
    };

    use super::*;

    const ME: u32 = 1000;

    pub fn process(pid: i32, uid: u32, name: &str, exe: &str, args: &[&str]) -> Proc {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let program = Program::new(name, Some(std::path::Path::new(exe)), &args);
        serde_json::from_value::<Proc>(serde_json::json!({
            "pid": pid, "ppid": 1, "name": name, "user": "sam", "uid": uid, "cpu": 0.0, "memory": 1, "threads": 1, "state": "S", "nice": 0,
            "cpu_time": 0.0, "started": 0.0, "start": 7, "read": null, "written": null, "command": args.join(" "), "program": program,
        }))
        .unwrap()
    }

    /// The item for `procs`: checked, can be chosen, what it says at the
    /// right, and what it does.
    fn item(procs: &[&Proc], list: &[String], st: &SupervisorState) -> (bool, bool, Option<String>, processes::BackgroundChange) {
        let ids: Vec<Id> = procs.iter().map(|p| p.id()).collect();
        let bar = menus(&Settings::default(), &[], Access::Mine, &ids, &[], processes::Background::of(procs, ME, list, st), false);
        let process = bar.iter().find(|m| m.title == "Process").unwrap();
        let at = process.items.iter().position(|i| matches!(i, MenuItem::Action(a) if a.label == "Background")).unwrap();
        assert!(matches!(&process.items[at - 1], MenuItem::Submenu(m) if m.title == "Priority"), "it comes after Priority");
        let MenuItem::Action(a) = &process.items[at] else { unreachable!() };
        let change = processes::BackgroundChange::of_command(&a.command, ME, |_| None, list).unwrap();
        (a.checked, a.enabled, a.detail.as_ref().map(|d| d.prefix.to_string()), change)
    }

    /// The change that puts `names` on the list or takes them off.
    fn change(on: bool, names: &[&str]) -> processes::BackgroundChange {
        processes::BackgroundChange { on, names: names.iter().map(|name| name.to_string()).collect() }
    }

    #[test]
    fn background_is_what_the_list_says_and_changes_it() {
        let cargo = Proc { ppid: 2, kernel_thread: Some(false), ..process(10, ME, "cargo", "/usr/bin/cargo", &["cargo", "build"]) };
        let train = process(11, ME, "python3", "/usr/bin/python3.14", &["python3", "train.py", "--epochs", "4"]);
        let shell = process(12, ME, "bash", "/usr/bin/bash", &["-bash"]);
        let build = process(13, ME, "build-script-bu", "/work/target/build/build-script-build", &["/work/target/build/build-script-build"]);
        let olo = process(14, ME, "olo-tracker", "/usr/bin/olo-tracker", &["olo-tracker"]);
        let another = process(15, 1001, "make", "/usr/bin/make", &["make"]);
        let kernel = Proc { kernel_thread: Some(true), memory: 0, ..process(16, ME, "kworker/0:1", "", &[]) };
        // (On the list or not, the list does nothing for what starts apps.)
        let app = process(17, ME, "flatpak", "/usr/bin/flatpak", &["flatpak", "run", "org.example.App"]);
        let lowered =
            |start| SupervisorState { lowered: vec![Lowered { pid: 13, start, name: "build-script-build".into(), started_by: Some("cargo".into()), ..Default::default() }], ..Default::default() };
        let st = lowered(7);
        let mut list = vec!["cargo".to_owned()];

        assert_eq!(item(&[&cargo], &list, &st), (true, true, None, change(false, &["cargo"])));
        assert_eq!(item(&[&train], &list, &st), (false, true, Some("train.py".into()), change(true, &["train.py"])));
        assert_eq!(item(&[&build], &list, &st), (false, true, Some("started by cargo".into()), change(true, &["build-script-build"])));
        // (Another had its number when the supervisor last said.)
        assert_eq!(item(&[&build], &list, &lowered(6)).2, Some("build-script-build".into()));
        for p in [&shell, &olo, &another, &kernel, &app] {
            assert!(!item(&[p], &list, &st).1, "{}", p.name);
        }
        // Several: checked when all that can be are; adds all, or removes all.
        // (A program that runs twice is one name.)
        let again = Proc { pid: 18, ..train.clone() };
        let several = [&cargo, &train, &shell, &again];
        let (on, can, detail, add) = item(&several, &list, &st);
        assert_eq!((on, can, detail, &add), (false, true, None, &change(true, &["train.py"])));
        add.make(&mut list);
        assert_eq!(list, ["cargo", "train.py"]);
        let (on, _, _, remove) = item(&several, &list, &st);
        assert!(on);
        remove.make(&mut list);
        assert!(list.is_empty());
        // Another copy of a program that is there by now: once is enough.
        for _ in 0..2 {
            change(true, &["cargo", "cargo"]).make(&mut list);
        }
        assert_eq!(list, ["cargo"]);
        // An agent's own words for it, for those it sees now.
        let asked = |command: &str| processes::BackgroundChange::of_command(command, ME, |pid| [&cargo, &train].into_iter().find(|p| p.pid == pid), &list);
        assert_eq!(asked("background:11:on"), Some(change(true, &["train.py"])));
        assert_eq!(asked("background:10,99:off"), Some(change(false, &["cargo"])));
        assert_eq!(asked("background:11:perhaps"), None);
    }

    /// The menu was shown for a process that has ended since, and whose
    /// number another has: the name the menu showed is put on the list, and
    /// the other's program isn't.
    #[test]
    fn a_menu_is_for_the_process_it_was_shown_for() {
        let dir = crate::test_dir::new("activity-");
        let path = dir.path().join("performance.json");
        PerformanceSettings::change_in(&path, |s| (s.enabled, s.background) = (true, Vec::new())).unwrap();
        let train = process(11, ME, "python3", "/usr/bin/python3.14", &["python3", "train.py"]);
        let command = processes::Background::of(&[&train], ME, &[], &SupervisorState::default()).item(Menu::new("")).items.into_iter().find_map(|i| match i {
            MenuItem::Action(a) => Some(a.command),
            _ => None,
        });
        let another = Proc { start: 8, ..process(11, ME, "make", "/usr/bin/make", &["make"]) };
        let change = processes::BackgroundChange::of_command(&command.unwrap(), ME, |_| Some(&another), &[]).unwrap();
        assert_eq!(change.save_in(&path), None);
        assert_eq!(PerformanceSettings::read_from(&path).unwrap().background, ["train.py"]);
    }

    /// Background chosen while nothing is lowered: the window offers to turn
    /// that on, and does that alone. Taking a name off says nothing.
    #[test]
    fn added_while_nothing_is_lowered_offers_to_turn_it_on() {
        let dir = crate::test_dir::new("activity-");
        let path = dir.path().join("performance.json");
        let chosen = |on| change(on, &["mine"]).save_in(&path);
        for (enabled, priorities, said) in [(true, true, None), (false, true, Some(processes::Said::NotLowering)), (true, false, Some(processes::Said::NotLowering))] {
            PerformanceSettings::change_in(&path, |s| (s.enabled, s.priorities) = (enabled, priorities)).unwrap();
            assert_eq!(chosen(true), said, "enabled: {enabled}, priorities: {priorities}");
            assert_eq!(chosen(false), None);
        }
        // A file that can't be read is left alone, and that is said.
        std::fs::write(&path, "{").unwrap();
        let Some(processes::Said::Unsaved(message)) = chosen(true) else { panic!("missing damaged settings alert") };
        assert!(message.contains("performance.json"), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    }
}

//! Every kit app's menus, for the command palette (apps/palette): each app
//! listens on a socket named after its process id, answering with the
//! menu bar of its last active window, flattened, and choosing a command
//! from it as if from the menu. app_server tells the palette which process
//! a window belongs to (`WindowInfo::pid`).
//!
//! Newline-delimited JSON, one request and one answer per connection:
//! `{"menus":true}` → [`Menus`]; `{"invoke":"cmd"}` → `{"ok":bool}`;
//! `{"menus_in":ID}` and `{"invoke_in":{"surface":ID,"command":"cmd"}}`:
//! the same for the window with that surface (`wl_surface` id), not the
//! front one (a window's tab menu: Close and Quit as the app's own), which
//! a program [`serve`] answers for declines (`{"unscoped":true}`);
//! `{"tree":true}` → a [`WindowTree`] per window: what each shows, as
//! an accessibility tree, made for one frame on demand (so agents read
//! the widgets, their text and places rather than pixels);
//! `{"tree_after_input":true}` → `{"trees":[…]}` after the app's Wayland
//! input and window loopers have processed the click. The live layout
//! lint and its tests use this to tell which tab or menu the click chose;
//! `{"window_picture":ID}` → `{"ready":bool}` for the layout lint's
//! screenshots, once the window's drawing has reached the compositor;
//! `{"hints":[ID…]}` → a [`WindowTree`] for each of the surfaces named
//! (their `wl_surface` ids), only what can be picked and what holds it,
//! as soon as those have drawn (app_server's keyboard hints, which must
//! not wait for windows nobody can see);
//! `{"focus":ID}` → `{"ok":true}`: give the keyboard to the widget with
//! that tree id (a slider or text field, which a click would change);
//! `{"frames":true}` → a [`FrameTimes`] per window (and open menu; a
//! closed menu's go to its window), since the last ask
//! (answered by the UI thread, so how long the answer takes is how long
//! the app keeps people waiting; tools/dev/perf-fuzz);
//! `{"review":true}` → a [`WindowReview`] per window: the layout review
//! (`layout_review`) of the frame each draws for it, at its scale;
//! `{"review_menus":true}` → the same, and a [`WindowReview`] of each menu
//! showing besides, marked `menu`, by the same checks but a window's inset
//! from its edges (a menu is a list, which sets its own): the layout lint's
//! look at what a tab whose click opens a menu offers (the plain review
//! leaves menus out, as a menu isn't a window's layout);
//! `{"path":ID}` → `{"path":"/…"}` (or null): the file or folder the
//! window with that surface shows (`Cx::set_path`), for its
//! tab's menu (Open in Tracker);
//! `{"lose_gpu":true}` → `{"ok":bool}`: debug builds only, mark the
//! GPU device lost, as a driver reset loses it, to test that the app
//! comes back (olo-kit's `upgrade::lost_compositor`);
//! `{"window_over":{"window":ID,"onto":ID|null,"x":X,"y":Y}}` and
//! `{"window_dropped":{…}}` → `{"ok":true}`: from app_server, a window of
//! ours moved over another of ours (surface ids, `onto`'s coordinates),
//! and let go there (`App::window_dropped`);
//! `{"move":MoveTo}` → [`crate::moving::Moved`]: the app, or one of its
//! windows, to another display's app_server (an agent screen's).
//!
//! A kit window includes `error` with `ok: false` when it refuses a
//! disabled menu item or cannot refresh the menu that lists it.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_protocol::UnixDeadlineStream;
use serde::{Deserialize, Serialize};

/// One menu item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The menus it is in ("File", "Open Recent").
    pub path: Vec<String>,
    pub label: String,
    pub command: String,
    /// Its keys as the menu shows them ("⌘⇧N"), if any.
    #[serde(default)]
    pub keys: Option<String>,
    pub enabled: bool,
    #[serde(default)]
    pub checked: bool,
}

/// An app's menu bar.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Menus {
    pub app_id: String,
    pub entries: Vec<Entry>,
    /// Whether the app handles the profile's Quit shortcut in windows
    /// without their own Quit command. Older apps leave this out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quit_shortcut: Option<bool>,
}

/// One thing in a window: a widget, or text drawn there.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiNode {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    /// AccessKit's role ("Button", "CheckBox", "TextInput", "Label", …);
    /// "Clickable" for an area that takes clicks but says nothing more
    /// (an icon, a list row, a menu title), named by the text inside it.
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The detail shown beside a menu item. Older clients read it in
    /// `value` when the item has no named swatch or window emoji.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Where it is in the window's content, in logical pixels.
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub enabled: bool,
    /// It takes clicks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clickable: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub focused: bool,
    /// Checked (check boxes, radio buttons), if it can be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    /// What a dropdown offers that doesn't show its items as things of
    /// their own (a web page's `<select>`, whose menu the browser draws):
    /// each one's words, so an agent knows what it can choose
    /// (`olo-screen select`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// A table row's index (from 0), and how many rows the table has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<usize>,
    /// A menu item standing for a minimized window (`menu::Action::minimized`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub minimized: bool,
    /// None of it shows: scrolled out of its scroll view, clipped away
    /// (its bounds as laid out). A node partly shown has the bounds of
    /// what shows, so a click at its middle lands on it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offscreen: bool,
    /// Still coming: what it shows will change by itself (a web page
    /// whose tab is loading, from Olo's Chrome extension). Agent Screens
    /// wait for it to finish before saying how the screen is after an
    /// action.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
    /// What lies over its middle from a layer of a web page's own (its
    /// sticky header, a fixed banner, a dialog's backdrop: "sticky
    /// Banner"), from Olo's Chrome extension: a click there reaches that
    /// instead, so Agent Screens scroll it clear first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered: Option<String>,
    /// What does what a click on it would, where it has no place of its
    /// own to click (Chrome's tabs: Chrome draws its tab strip, and the
    /// extension can't see where): a command of its program's, as
    /// `{"invoke":…}` takes it ("tab 1234"). Agent Screens' `click` sends
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// A shown, enabled and editable field. This query carries no values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldLabel {
    pub role: String,
    pub name: Option<String>,
    pub focused: bool,
}

/// What one window shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowTree {
    pub title: String,
    /// The content's logical size.
    pub width: u32,
    pub height: u32,
    pub active: bool,
    /// A layer surface's namespace ("deskbar"); None for a window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Its `wl_surface`'s protocol id, when asked for by it (`hints`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<u32>,
    /// The file or folder it shows (`Cx::set_path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// In tree order, a node's children after it.
    pub nodes: Vec<UiNode>,
}

impl WindowTree {
    /// Only what takes clicks, and what holds it (the boxes hints group
    /// by): a window's text, which can be thousands of nodes, goes.
    pub fn pickable(mut self) -> WindowTree {
        use std::collections::HashMap;
        let index: HashMap<u64, usize> = self.nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
        let mut keep: Vec<bool> = self.nodes.iter().map(|n| n.clickable && !n.offscreen).collect();
        // Children come after their parents: from the end, each kept one
        // keeps its parent.
        for i in (0..self.nodes.len()).rev() {
            if keep[i]
                && let Some(&p) = self.nodes[i].parent.and_then(|p| index.get(&p))
            {
                keep[p] = true;
            }
        }
        let mut keep = keep.into_iter();
        self.nodes.retain(|_| keep.next().unwrap_or(false));
        self
    }
}

/// How one window kept up since the last ask: frames drawn, and the
/// slowest and total time drawing them (microseconds, from taking its
/// input to handing the frame to the GPU), and what draws them: the
/// adapter's name, API and kind ("Apple M2 (Vulkan, IntegratedGpu)"; a
/// `Cpu` one is software rendering, which should never happen).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameTimes {
    pub title: String,
    pub frames: u32,
    pub slowest_us: u64,
    pub total_us: u64,
    #[serde(default)]
    pub adapter: String,
    /// Each frame drawn, the last [`MARKS`] of them: when, and where its
    /// scroll views were, so a scroll's smoothness can be measured
    /// (tools/dev/scroll-check).
    #[serde(default)]
    pub marks: Vec<FrameMark>,
}

/// How many [`FrameMark`]s a window keeps between asks.
pub const MARKS: usize = 1200;

/// One frame a window drew.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameMark {
    /// When it began to be drawn (olo-kit: by the display thread, with
    /// what had come in by then), in CLOCK_MONOTONIC microseconds (the
    /// clock app_server and input events go by): how evenly frames come
    /// is read from these (`tools/dev/scroll-check`, the benchmark).
    pub at_us: u64,
    /// How long it took, to handing it to the GPU (olo-kit: the
    /// looper's work on what it shows, and the display thread's drawing
    /// of it).
    pub us: u32,
    /// Of that, the toolkit's and the app's own code (laying out and
    /// painting: on olo-kit, the looper's work).
    #[serde(default)]
    pub ui_us: u32,
    /// Setting the GPU surface up (made, or its swapchain configured
    /// for a new size).
    #[serde(default)]
    pub setup_us: u32,
    /// Turning shapes into triangles (none: the Interface Kit draws its
    /// primitives as they are).
    #[serde(default)]
    pub tessellate_us: u32,
    /// Waiting for a buffer to draw in (the compositor still showing
    /// the others).
    #[serde(default)]
    pub acquire_us: u32,
    /// Uploading textures and triangles, recording, submitting and
    /// presenting.
    #[serde(default)]
    pub submit_us: u32,
    /// The offset each scroll view in it showed (content x, y at its
    /// top left) and the furthest it scrolls to (x, y), in the order
    /// they were drawn: an offset past either end is the content pulled
    /// past its edge.
    pub scrolls: Vec<[f32; 4]>,
}

/// What the layout review (the kit's `layout_review`) found in one
/// window's frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowReview {
    pub title: String,
    /// The content's logical size, and the scale it was drawn at.
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    /// Drawn in a dark look (dark or night): a lint that changed the look
    /// waits for this rather than for a while.
    #[serde(default)]
    pub dark: bool,
    /// A layer surface's namespace ("deskbar"); None for a window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Its `wl_surface`'s protocol id ([`olo_protocol::WindowInfo::surface`]),
    /// which tells two windows of the same title apart: a review of one
    /// window is that window's alone (`olo screen review --window`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<u32>,
    /// The window is on its way to another size (one that follows what
    /// it shows, laid out for what just came but not yet as tall): what
    /// was found is of a window nobody is shown, so a lint asks again
    /// rather than report it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resizing: bool,
    /// A menu showing, not a window (only in `{"review_menus":true}`'s
    /// answer: the plain review leaves menus out).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub menu: bool,
    pub findings: Vec<crate::review::Finding>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    Menus(bool),
    Invoke(String),
    MenusIn(u32),
    InvokeIn(InvokeIn),
    /// [`Ask::MenusIn`] and [`Ask::InvokeIn`] for one window named by
    /// an agent (`olo-screen --window`): asks a program older than these
    /// can't read, so never answers, rather than taking the command for
    /// whichever of its windows (an older Chrome or Slack helper took a
    /// window's command for the first: Astra's review, 2026-11-28).
    MenusWindow(u32),
    InvokeWindow(InvokeIn),
    /// True asks for the whole tree. False allows a program to send
    /// only its window metadata and focused control. Older apps return
    /// the whole tree in either case.
    Tree(bool),
    TreeAfterInput(bool),
    WindowPicture(u32),
    FieldLabels(u32),
    Hints(Vec<u32>),
    Focus(u64),
    FocusIn(FocusIn),
    Frames(bool),
    Review(bool),
    /// [`Ask::Review`] with each menu showing reviewed too: a question of
    /// its own, so the plain review's answer stays as it was, and a
    /// program older than it, which can't read it, answers nothing.
    ReviewMenus(bool),
    Path(u32),
    About(u32),
    LoseGpu(bool),
    WindowOver(WindowAt),
    WindowDropped(WindowAt),
    Move(crate::moving::MoveTo),
}

/// A widget of one window to give the keyboard to: `node` is its id in
/// the tree of the window whose surface has protocol id `surface` (a
/// tree's ids are its window's own).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FocusIn {
    pub surface: u32,
    pub node: u64,
}

/// A command to choose in one window's menus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvokeIn {
    pub surface: u32,
    pub command: String,
    /// The desktop can pass the activation from a menu selection to
    /// the window that handles the command. Older clients omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<String>,
}

/// app_server's word that a window of ours being moved is over another
/// of ours (`onto`, its surface; None: no longer), at (`x`, `y`) in it, or
/// was let go there (`window_dropped`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct WindowAt {
    pub window: u32,
    pub onto: Option<u32>,
    pub x: f64,
    pub y: f64,
}

/// The result of giving a command to a kit window.
#[derive(Debug, PartialEq, Eq)]
pub enum InvocationResult {
    Handled(bool),
    Disabled,
    MenusUnavailable,
}

/// A question for the UI thread, answered through `reply`.
pub enum Query {
    Menus(mpsc::Sender<Menus>),
    Invoke(String, mpsc::Sender<InvocationResult>),
    /// The same in the window with the surface with this protocol id.
    MenusIn(u32, mpsc::Sender<Menus>),
    InvokeIn(InvokeIn, mpsc::Sender<InvocationResult>),
    Tree(mpsc::Sender<Vec<WindowTree>>),
    TreeAfterInput(mpsc::Sender<Option<Vec<WindowTree>>>),
    WindowPicture(u32, mpsc::Sender<bool>),
    FieldLabels(u32, mpsc::Sender<Option<Vec<FieldLabel>>>),
    /// The trees of the surfaces with these protocol ids, pickable only.
    Hints(Vec<u32>, mpsc::Sender<Vec<WindowTree>>),
    /// Give the keyboard to this widget in the active window and report
    /// whether it took focus.
    Focus(u64, mpsc::Sender<bool>),
    /// The same in the window with this surface; whether it took it.
    FocusIn(FocusIn, mpsc::Sender<bool>),
    Frames(mpsc::Sender<Vec<FrameTimes>>),
    Review(mpsc::Sender<Vec<WindowReview>>),
    /// The review and each menu showing's, marked `menu`.
    ReviewMenus(mpsc::Sender<Vec<WindowReview>>),
    /// The path of the window with the surface with this protocol id.
    Path(u32, mpsc::Sender<Option<PathBuf>>),
    /// What that window says of itself for an assistant ([`about`]).
    About(u32, mpsc::Sender<Option<String>>),
    /// Mark the GPU device lost (debug builds; a test of losing it).
    LoseGpu(mpsc::Sender<bool>),
    WindowOver(WindowAt),
    WindowDropped(WindowAt),
    /// Go to another display, or send a window there.
    Move(crate::moving::MoveTo, MoveReply),
}

/// A whole app replaces itself inside the move handler. The listener
/// cannot wait for that handler to return and then write the answer.
pub struct MoveReply(UnixStream);

impl MoveReply {
    /// Send one complete line and close the connection before exec.
    pub fn send(self, answer: crate::moving::Moved) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(&answer)?;
        line.push(b'\n');
        UnixDeadlineStream::from_stream_until(self.0, Instant::now() + WAIT).write_all(&line)
    }
}

/// How long a tree may take: every window draws a frame for it.
const TREE_WAIT: Duration = Duration::from_millis(1500);

/// The lint's opt-in tree request waits for its display and window loopers.
pub const INPUT_TREE_HANG_GUARD: Duration = Duration::from_secs(60);

/// One pass over the windows, and the longer pass for a layout review.
pub const WINDOW_WAIT: Duration = Duration::from_secs(1);
pub const REVIEW_WAIT: Duration = Duration::from_secs(3);

// Menus and trees wait on the same window loopers. Leave time for the
// reply to reach the caller after the app has finished answering.
const WAIT: Duration = TREE_WAIT;
const REPLY_GRACE: Duration = Duration::from_millis(400);

/// A page may have to check several enclosing frames before it can
/// deliver an action. The caller allows extra time to find the window.
pub const PAGE_ACTION_WAIT: Duration = Duration::from_secs(2);

/// A Browser command carries the operation and field value after the key.
/// Only the key belongs in traces or a command receipt.
pub fn page_key(command: &str) -> Option<&str> {
    command.starts_with("web ").then(|| command.split('\t').next().unwrap_or_default())
}

fn invocation_result(page: bool, reply: mpsc::Receiver<InvocationResult>) -> serde_json::Result<String> {
    let result = reply.recv_timeout(if page { PAGE_ACTION_WAIT } else { WAIT });
    let answer = match result {
        Ok(InvocationResult::Handled(ok)) => serde_json::json!({ "ok": ok }),
        Ok(InvocationResult::Disabled) => serde_json::json!({ "ok": false, "error": "menu item is disabled" }),
        Ok(InvocationResult::MenusUnavailable) => serde_json::json!({ "ok": false, "error": "menu is temporarily unavailable" }),
        Err(_) if page => serde_json::json!({ "unconfirmed": true }),
        Err(_) => serde_json::json!({ "ok": false }),
    };
    serde_json::to_string(&answer)
}

/// How long a move may take to be under way (its state saved, a copy
/// started).
pub(crate) const MOVE_REQUEST_LIMIT: Duration = Duration::from_secs(4).saturating_add(REPLY_GRACE);

fn socket_path(pid: u32) -> PathBuf {
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    socket_path_in(&rt, pid)
}

fn socket_path_in(runtime: &std::path::Path, pid: u32) -> PathBuf {
    runtime.join(format!("olo-menus-{pid}.sock"))
}

/// The socket's owner: removes it when the app ends.
pub struct Listening(PathBuf);

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The program at the other end of `s`, as "name (pid)".
fn peer(s: &UnixStream) -> String {
    let Some(pid) = peer_pid(s) else { return "unknown".into() };
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    format!("{} ({pid})", name.trim())
}

fn peer_pid(s: &UnixStream) -> Option<i32> {
    use std::os::fd::AsRawFd;
    // SAFETY: an all-zero ucred is valid, and getsockopt writes at most
    // `len` bytes into it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let got = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (got == 0).then_some(cred.pid)
}

/// Remove the sockets of apps that died without cleaning up, and the
/// state an app left for its next self that never came (`restore`: killed
/// between writing it and re-executing, as a session ends): named by a
/// pid that has gone, nothing can claim it.
fn sweep(ours: &std::path::Path) {
    let Some(dir) = ours.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        let pid = name.strip_prefix("olo-menus-").and_then(|n| n.strip_suffix(".sock")).or_else(|| name.strip_prefix("olo-restore-").and_then(|n| n.strip_suffix(".json")));
        let Some(pid) = pid.and_then(|s| s.parse::<libc::pid_t>().ok()).filter(|pid| *pid > 0) else { continue };
        // SAFETY: signal zero checks a single process without signalling
        // it. Only ESRCH means it is gone. EPERM can mean a live app.
        if unsafe { libc::kill(pid, 0) } == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

// Both listeners serve one connection at a time. A partial line or a
// caller that never reads its reply must let the next question through.
fn read_request(socket: UnixStream) -> Option<(UnixStream, String)> {
    let mut reader = BufReader::new(UnixDeadlineStream::from_stream_until(socket, Instant::now() + WAIT));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    reader.get_ref().check_deadline().ok()?;
    Some((reader.into_inner().into_stream(), line))
}

fn send_answer(socket: UnixStream, answer: serde_json::Result<String>) {
    if let Ok(mut line) = answer {
        line.push('\n');
        let _ = UnixDeadlineStream::from_stream_until(socket, Instant::now() + WAIT).write_all(line.as_bytes());
    }
}

/// Answer on our socket; questions reach the UI thread through `to`.
pub fn listen(to: impl Fn(Query) + Send + 'static) -> Option<Listening> {
    let path = socket_path(std::process::id());
    let _ = std::fs::remove_file(&path);
    sweep(&path);
    let listener = UnixListener::bind(&path).ok()?;
    std::thread::Builder::new()
        .name("menus".into())
        .spawn(move || {
            for s in listener.incoming().flatten() {
                let Some((s, line)) = read_request(s) else { continue };
                let answer = match serde_json::from_str::<Ask>(&line) {
                    Ok(Ask::Menus(_)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::Menus(tx));
                        serde_json::to_string(&rx.recv_timeout(WAIT).unwrap_or_default())
                    }
                    Ok(Ask::Invoke(cmd)) => {
                        // It acts as if chosen from the menu: say who chose it.
                        let key = page_key(&cmd);
                        tracing::info!(command = %key.unwrap_or(&cmd), by = %peer(&s), "asked to choose a menu command");
                        let page = key.is_some();
                        let (tx, rx) = mpsc::channel();
                        to(Query::Invoke(cmd, tx));
                        invocation_result(page, rx)
                    }
                    Ok(Ask::MenusIn(surface) | Ask::MenusWindow(surface)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::MenusIn(surface, tx));
                        serde_json::to_string(&rx.recv_timeout(WAIT).unwrap_or_default())
                    }
                    Ok(Ask::InvokeIn(ask) | Ask::InvokeWindow(ask)) => {
                        let key = page_key(&ask.command);
                        tracing::info!(command = %key.unwrap_or(&ask.command), surface = ask.surface, by = %peer(&s), "asked to choose a window's menu command");
                        let page = key.is_some();
                        let (tx, rx) = mpsc::channel();
                        to(Query::InvokeIn(ask, tx));
                        invocation_result(page, rx)
                    }
                    Ok(Ask::Focus(id)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::Focus(id, tx));
                        serde_json::to_string(&serde_json::json!({ "ok": rx.recv_timeout(WAIT).unwrap_or(false) }))
                    }
                    Ok(Ask::FocusIn(ask)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::FocusIn(ask, tx));
                        serde_json::to_string(&serde_json::json!({ "ok": rx.recv_timeout(WAIT).unwrap_or(false) }))
                    }
                    Ok(Ask::Tree(_)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::Tree(tx));
                        serde_json::to_string(&rx.recv_timeout(TREE_WAIT).unwrap_or_default())
                    }
                    Ok(Ask::TreeAfterInput(_)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::TreeAfterInput(tx));
                        let value = match rx.recv_timeout(INPUT_TREE_HANG_GUARD).ok().flatten() {
                            Some(trees) => serde_json::json!({ "trees": trees }),
                            None => serde_json::json!({ "error": "app input hang guard expired" }),
                        };
                        serde_json::to_string(&value)
                    }
                    Ok(Ask::WindowPicture(surface)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::WindowPicture(surface, tx));
                        serde_json::to_string(&serde_json::json!({ "ready": rx.recv_timeout(TREE_WAIT).unwrap_or(false) }))
                    }
                    Ok(Ask::FieldLabels(surface)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::FieldLabels(surface, tx));
                        serde_json::to_string(&rx.recv_timeout(TREE_WAIT).ok().flatten())
                    }
                    Ok(Ask::Hints(surfaces)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::Hints(surfaces, tx));
                        serde_json::to_string(&rx.recv_timeout(TREE_WAIT).unwrap_or_default())
                    }
                    Ok(Ask::Frames(_)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::Frames(tx));
                        serde_json::to_string(&rx.recv_timeout(TREE_WAIT).unwrap_or_default())
                    }
                    Ok(Ask::Review(_)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::Review(tx));
                        serde_json::to_string(&rx.recv_timeout(TREE_WAIT).unwrap_or_default())
                    }
                    Ok(Ask::ReviewMenus(_)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::ReviewMenus(tx));
                        serde_json::to_string(&rx.recv_timeout(TREE_WAIT).unwrap_or_default())
                    }
                    Ok(Ask::Path(surface)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::Path(surface, tx));
                        serde_json::to_string(&serde_json::json!({ "path": rx.recv_timeout(WAIT).ok().flatten() }))
                    }
                    Ok(Ask::About(surface)) => {
                        let (tx, rx) = mpsc::channel();
                        to(Query::About(surface, tx));
                        serde_json::to_string(&serde_json::json!({ "about": rx.recv_timeout(WAIT).ok().flatten() }))
                    }
                    Ok(Ask::WindowOver(at)) => {
                        to(Query::WindowOver(at));
                        serde_json::to_string(&serde_json::json!({ "ok": true }))
                    }
                    Ok(Ask::WindowDropped(at)) => {
                        to(Query::WindowDropped(at));
                        serde_json::to_string(&serde_json::json!({ "ok": true }))
                    }
                    Ok(Ask::Move(to_go)) => {
                        tracing::info!(window = ?to_go.surface, by = %peer(&s), "asked to move to another display");
                        // UnixListener accepts close-on-exec. Give the handler
                        // the only copy so even a successful exec leaves none.
                        to(Query::Move(to_go, MoveReply(s)));
                        continue;
                    }
                    Ok(Ask::LoseGpu(_)) => {
                        tracing::warn!(by = %peer(&s), "asked to lose the GPU device");
                        let (tx, rx) = mpsc::channel();
                        to(Query::LoseGpu(tx));
                        serde_json::to_string(&serde_json::json!({ "ok": rx.recv_timeout(WAIT).unwrap_or(false) }))
                    }
                    Err(_) => continue,
                };
                send_answer(s, answer);
            }
        })
        .ok()?;
    Some(Listening(path))
}

/// Answer `tree` for process `pid`, a program that isn't a kit app (the
/// Olo extension's host does it for Chrome): `trees` is called on the
/// listening thread for each question and may take up to `TREE_WAIT`.
/// Its menus are empty and nothing can be invoked. Runs until the
/// process ends; the socket is left for the next sweep.
pub fn serve_trees(pid: u32, app_id: &str, trees: impl Fn() -> Vec<WindowTree> + Send + 'static) -> std::io::Result<Serving> {
    serve(pid, Served { app_id: app_id.to_owned(), trees: Box::new(trees), menus: Box::new(Vec::new), invoke: Box::new(|_| false) })
}

/// A socket being answered by [`serve`]: `stop` ends it (its thread, its
/// listening), for a helper that takes the socket again after another
/// had it, so the listening it did before isn't left behind, a thread
/// asleep on a socket nobody can reach, at each taking.
pub struct Serving {
    listener: UnixListener,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Serving {
    pub fn stop(&self) {
        use std::os::fd::AsRawFd as _;
        self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        // (Its thread, asleep in accept, wakes to an error and ends.)
        // SAFETY: the listener is ours and open: shutting it down only
        // ends what's waiting on it.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
    }
}

/// What [`serve`] answers for a program that isn't a kit app.
pub struct Served {
    /// The app id its menus are for.
    pub app_id: String,
    /// Its windows' widget trees (it can't tell its surfaces apart: all of
    /// them, matched by title and size); may take up to `TREE_WAIT`.
    pub trees: Box<dyn Fn() -> Vec<WindowTree> + Send>,
    /// Its commands, as menu items (the palette lists them); quick.
    pub menus: Box<dyn Fn() -> Vec<Entry> + Send>,
    /// Do a command of `menus`'; whether it was done. Quick.
    pub invoke: Box<dyn Fn(&str) -> bool + Send>,
}

/// Answer a kit app's socket for process `pid`, a program that isn't one
/// (the Olo extension's host does it for Chrome, and for olo-slack's
/// Chrome with Slack's commands), with `served`. Runs until the process
/// ends, or the [`Serving`] it returns is stopped; the socket is left for
/// the next sweep.
pub fn serve(pid: u32, served: Served) -> std::io::Result<Serving> {
    serve_with_focus(pid, served, None)
}

/// An application can answer a focus request without constructing
/// a whole page. Keep every window for title and size matching.
pub fn serve_with_focus(pid: u32, served: Served, focused: Option<Box<dyn Fn() -> Vec<WindowTree> + Send>>) -> std::io::Result<Serving> {
    let path = socket_path(pid);
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let serving = Serving { listener: listener.try_clone()?, stopped: Default::default() };
    let stopped = serving.stopped.clone();
    std::thread::Builder::new().name("trees".into()).spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else {
                if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                continue;
            };
            let Some((s, line)) = read_request(s) else { continue };
            let answer = match serde_json::from_str::<Ask>(&line) {
                Ok(Ask::Menus(_)) => serde_json::to_string(&Menus { app_id: served.app_id.clone(), entries: (served.menus)(), quit_shortcut: None }),
                Ok(Ask::Invoke(cmd)) => {
                    tracing::info!(command = %page_key(&cmd).unwrap_or(&cmd), by = %peer(&s), "asked to choose a command");
                    serde_json::to_string(&serde_json::json!({ "ok": (served.invoke)(&cmd) }))
                }
                // One window's menus or command: what a served program
                // can't tell apart (its windows' surfaces are
                // olo-wlproxy's, its commands the whole program's), so
                // declined, said so (`invoke_in_or_unscoped`), rather
                // than done in whichever window (two Slack windows: the
                // first took both; Astra's review, 2026-11-28).
                Ok(Ask::MenusIn(_) | Ask::MenusWindow(_)) => serde_json::to_string(&serde_json::json!({ "unscoped": true })),
                Ok(Ask::InvokeIn(_) | Ask::InvokeWindow(_)) => serde_json::to_string(&serde_json::json!({ "ok": false, "unscoped": true })),
                Ok(Ask::Focus(_) | Ask::FocusIn(_) | Ask::LoseGpu(_) | Ask::WindowOver(_) | Ask::WindowDropped(_)) => serde_json::to_string(&serde_json::json!({ "ok": false })),
                Ok(Ask::Frames(_)) => serde_json::to_string(&Vec::<FrameTimes>::new()),
                Ok(Ask::Review(_) | Ask::ReviewMenus(_)) => serde_json::to_string(&Vec::<WindowReview>::new()),
                Ok(Ask::Move(_)) => serde_json::to_string(&crate::moving::Moved::failed(crate::moving::NOT_KIT)),
                Ok(Ask::Path(_)) => serde_json::to_string(&serde_json::json!({ "path": null })),
                Ok(Ask::About(_)) => serde_json::to_string(&serde_json::json!({ "about": null })),
                Ok(Ask::Tree(false)) => serde_json::to_string(&focused.as_ref().unwrap_or(&served.trees)()),
                Ok(Ask::Tree(true) | Ask::Hints(_)) => serde_json::to_string(&(served.trees)()),
                Ok(Ask::TreeAfterInput(_)) => Ok(r#"{"error":"app does not support an after-input tree"}"#.into()),
                Ok(Ask::WindowPicture(_)) => Ok(r#"{"ready":false}"#.into()),
                Ok(Ask::FieldLabels(_)) => Ok("null".into()),
                Err(_) => continue,
            };
            send_answer(s, answer);
        }
    })?;
    Ok(serving)
}

/// How long [`serve_trees`]' `trees` may take.
pub const TREE_WAIT_FOR: Duration = TREE_WAIT;

/// Whether process `pid`'s socket for agents has someone behind it
/// ([`serve`]'s, or a kit app's): for a program whose socket one of
/// several helpers answers, to know when the one that did has gone.
pub fn answered(pid: u32) -> bool {
    UnixDeadlineStream::connect_until(&socket_path(pid), Instant::now() + WAIT).is_ok()
}

fn ask(pid: u32, ask: &Ask) -> Option<String> {
    let budget = match ask {
        Ask::TreeAfterInput(_) => INPUT_TREE_HANG_GUARD + REPLY_GRACE,
        Ask::Review(_) | Ask::ReviewMenus(_) => REVIEW_WAIT + REPLY_GRACE,
        Ask::Invoke(command) | Ask::InvokeIn(InvokeIn { command, .. }) | Ask::InvokeWindow(InvokeIn { command, .. }) if page_key(command).is_some() => PAGE_ACTION_WAIT + TREE_WAIT,
        // These first find the window, then ask it to act.
        Ask::Invoke(_) | Ask::InvokeIn(_) | Ask::InvokeWindow(_) | Ask::Focus(_) => WINDOW_WAIT * 2 + REPLY_GRACE,
        _ => WAIT + REPLY_GRACE,
    };
    let deadline = Instant::now() + budget;
    let socket = UnixDeadlineStream::connect_until(&socket_path(pid), deadline).ok()?.into_stream();
    if matches!(ask, Ask::FieldLabels(_)) && peer_pid(&socket).and_then(|p| u32::try_from(p).ok()) != Some(pid) {
        return None;
    }
    let mut stream = UnixDeadlineStream::from_stream_until(socket, deadline);
    let mut line = serde_json::to_string(ask).ok()?;
    line.push('\n');
    stream.write_all(line.as_bytes()).ok()?;
    let mut answer = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut answer).ok()?;
    reader.get_ref().check_deadline().ok()?;
    Some(answer)
}

/// The menus of the kit app with process id `pid` (None if it isn't one,
/// or doesn't answer in time). Blocks briefly: call it off the UI thread.
pub fn menus(pid: u32) -> Option<Menus> {
    serde_json::from_str(&ask(pid, &Ask::Menus(true))?).ok()
}

/// Choose `command` from the menus of the app with process id `pid`, in
/// its last active window. Blocks briefly: call it off the UI thread.
pub fn invoke(pid: u32, command: &str) -> bool {
    ask(pid, &Ask::Invoke(command.to_owned())).and_then(|a| serde_json::from_str::<serde_json::Value>(&a).ok()).is_some_and(|v| v["ok"] == true)
}

/// The menus of the window with surface `surface` (its protocol id,
/// [`olo_protocol::WindowInfo::surface`]) of the kit app with process id
/// `pid` (None if it isn't one, or doesn't answer in time). Blocks
/// briefly: call it off the UI thread.
pub fn menus_in(pid: u32, surface: u32) -> Option<Menus> {
    serde_json::from_str(&ask(pid, &Ask::MenusIn(surface))?).ok()
}

/// Choose `command` from the menus of that window, as if from its menu
/// bar (its own Close, which may ask first). Blocks briefly: call it off
/// the UI thread.
pub fn invoke_in(pid: u32, surface: u32, command: &str) -> bool {
    ask(pid, &Ask::InvokeIn(InvokeIn { surface, command: command.to_owned(), activation: None })).and_then(|a| serde_json::from_str::<serde_json::Value>(&a).ok()).is_some_and(|v| v["ok"] == true)
}

/// What a program said to an ask for one of its windows alone
/// ([`invoke_window`], [`menus_window`]).
#[derive(Debug, PartialEq)]
pub enum InWindow<T> {
    /// It took it: what came of it.
    Done(T),
    /// It can't tell its windows apart ([`serve`]'s: Chrome's, Slack's):
    /// its commands and menus are the whole program's.
    Unscoped,
    /// The program gave no usable answer. A page may have acted
    /// before its reply timed out. Check the page before trying again.
    Unanswered,
}

/// Choose `command` from the menus of the window with surface `surface`
/// of the program with process id `pid`, and only there: a program that
/// can't do that never does it in another window ([`Ask::InvokeWindow`]).
/// Blocks briefly: call it off the UI thread.
pub fn invoke_window(pid: u32, surface: u32, command: &str) -> InWindow<bool> {
    invoke_window_with_activation(pid, surface, command, None)
}

/// Like `invoke_window`, with the desktop's xdg-activation token for
/// bringing an existing window forward after the menu closes.
pub fn invoke_window_with_activation(pid: u32, surface: u32, command: &str, activation: Option<String>) -> InWindow<bool> {
    let answer = ask(pid, &Ask::InvokeWindow(InvokeIn { surface, command: command.to_owned(), activation })).and_then(|a| serde_json::from_str::<serde_json::Value>(&a).ok());
    match answer {
        Some(v) if v["unscoped"] == true => InWindow::Unscoped,
        Some(v) if v.get("ok").is_some() => InWindow::Done(v["ok"] == true),
        _ => InWindow::Unanswered,
    }
}

/// That window's menus alone ([`invoke_window`]'s rule). Blocks briefly:
/// call it off the UI thread.
pub fn menus_window(pid: u32, surface: u32) -> InWindow<Menus> {
    let Some(answer) = ask(pid, &Ask::MenusWindow(surface)).and_then(|a| serde_json::from_str::<serde_json::Value>(&a).ok()) else { return InWindow::Unanswered };
    if answer["unscoped"] == true {
        return InWindow::Unscoped;
    }
    serde_json::from_value(answer).map_or(InWindow::Unanswered, InWindow::Done)
}

/// Ask the app with process id `pid` to focus widget `node`. Returns
/// true if the widget took focus. Call it off the UI thread.
pub fn focus(pid: u32, node: u64) -> bool {
    ask(pid, &Ask::Focus(node)).and_then(|a| serde_json::from_str::<serde_json::Value>(&a).ok()).is_some_and(|v| v["ok"] == true)
}

/// Give the keyboard to the widget with tree id `node` of the window
/// whose surface has protocol id `surface`, in the kit app with process
/// id `pid`; whether it took it. Blocks briefly: call it off the UI
/// thread.
pub fn focus_in(pid: u32, surface: u32, node: u64) -> bool {
    ask(pid, &Ask::FocusIn(FocusIn { surface, node })).and_then(|a| serde_json::from_str::<serde_json::Value>(&a).ok()).is_some_and(|v| v["ok"] == true)
}

/// What the windows of the kit app with process id `pid` show (None if
/// it isn't one, or doesn't answer in time). Blocks for up to two
/// seconds: call it off the UI thread.
pub fn tree(pid: u32) -> Option<Vec<WindowTree>> {
    serde_json::from_str(&ask(pid, &Ask::Tree(true))?).ok()
}

/// Read the same windows as [`tree`], allowing a shorter reply
/// containing only the focused control in each window.
pub fn focus_tree(pid: u32) -> Option<Vec<WindowTree>> {
    serde_json::from_str(&ask(pid, &Ask::Tree(false))?).ok()
}

/// The labels and focus of one exact kit surface's editable fields.
pub fn field_labels(pid: u32, surface: u32) -> Option<Vec<FieldLabel>> {
    serde_json::from_str(&ask(pid, &Ask::FieldLabels(surface))?).ok().flatten()
}

/// The file or folder the window with surface `surface` (its protocol
/// id, [`olo_protocol::WindowInfo::surface`]) of the kit app with process
/// id `pid` shows, if it says (`Cx::set_path`). Blocks briefly:
/// call it off the UI thread.
pub fn path(pid: u32, surface: u32) -> Option<PathBuf> {
    let answer: serde_json::Value = serde_json::from_str(&ask(pid, &Ask::Path(surface))?).ok()?;
    answer["path"].as_str().map(PathBuf::from)
}

/// What the window with surface `surface` of the kit app with process id
/// `pid` says of itself for an assistant asked a question from it
/// (`{"about":ID}`; `olo_kit::agent::about_from`): a few plain lines, what
/// the person is in the middle of there (Terminal: the shell, its folder,
/// what's running, what's selected). None where it says nothing. The
/// palette's /ask sends it with a question asked with that window in
/// front. Blocks briefly: call it off the UI thread.
pub fn about(pid: u32, surface: u32) -> Option<String> {
    let answer: serde_json::Value = serde_json::from_str(&ask(pid, &Ask::About(surface))?).ok()?;
    answer["about"].as_str().map(str::to_owned)
}

/// Ask the Kit app to move within both the caller's deadline and the Move allowance.
pub(crate) fn ask_move(pid: u32, to: &crate::moving::MoveTo, deadline: Instant, runtime: Option<&std::path::Path>) -> Option<crate::moving::Moved> {
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let deadline = deadline.min(now + MOVE_REQUEST_LIMIT);
    let mut line = serde_json::to_vec(&Ask::Move(to.clone())).ok()?;
    line.push(b'\n');
    let socket = runtime.map_or_else(|| socket_path(pid), |root| socket_path_in(root, pid));
    let mut stream = olo_protocol::UnixDeadlineStream::connect_until(&socket, deadline).ok()?;
    stream.write_all(&line).ok()?;
    let mut reader = BufReader::new(stream);
    let mut answer = String::new();
    reader.read_line(&mut answer).ok()?;
    reader.get_ref().check_deadline().ok()?;
    serde_json::from_str(&answer).ok()
}

/// The layout review of each window of the kit app with process id
/// `pid` (None if it isn't one, or doesn't answer in time). Blocks for
/// the review and its reply. Call it off the UI thread.
pub fn review(pid: u32) -> Option<Vec<WindowReview>> {
    serde_json::from_str(&ask(pid, &Ask::Review(true))?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_invocation;
    use std::process::{Child, Command, Stdio};

    #[cfg(target_os = "linux")]
    use crate::test_child::wait;

    #[cfg(not(target_os = "linux"))]
    fn wait(app: &mut Child, deadline: Instant) -> std::process::ExitStatus {
        while Instant::now() < deadline {
            if let Some(status) = app.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = app.kill();
        let _ = app.wait();
        panic!("the command server did not exit");
    }

    // listen() sweeps the app's runtime folder. Give each test a private
    // one with room for the socket name, even under a long TMPDIR.
    fn socket_child(piped: bool) -> Option<(tempfile::TempDir, Child)> {
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let invocation = test_invocation::Invocation { marker: "OLO_TEST_MENUS", test, args: &["--exact", test, "--nocapture"] };
        if invocation.is_child() {
            return None;
        }
        let dir = crate::test_dir::with_limit("menus-", 107 - "/olo-menus-4294967295.sock".len());
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear().env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("TMPDIR", dir.path());
        if piped {
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
        }
        let child = invocation.prepare(&mut command).spawn().unwrap();
        Some((dir, child))
    }

    fn private_runtime() -> bool {
        let Some((_dir, mut child)) = socket_child(false) else { return true };
        assert!(wait(&mut child, Instant::now() + Duration::from_secs(60)).success());
        false
    }

    #[test]
    fn invocation_replies_keep_their_wire_meaning() {
        use serde_json::{Value, json};

        if !private_runtime() {
            return;
        }

        let _listener = listen(|query| {
            let (command, reply) = match query {
                Query::Invoke(command, reply) => (command, reply),
                Query::InvokeIn(ask, reply) => {
                    assert_eq!(ask.surface, 42);
                    assert_eq!(ask.activation.as_deref(), (ask.command == "review").then_some("menu-selection"));
                    (ask.command, reply)
                }
                _ => panic!("expected an invocation"),
            };
            let result = match command.as_str() {
                "save" | "review" => InvocationResult::Handled(true),
                "save-after-redraw" => {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(600));
                        let _ = reply.send(InvocationResult::Handled(true));
                    });
                    return;
                }
                "unknown" => InvocationResult::Handled(false),
                "copy" => InvocationResult::Disabled,
                "print" => InvocationResult::MenusUnavailable,
                "web submit" => return,
                _ => panic!("unexpected command"),
            };
            reply.send(result).unwrap();
        })
        .unwrap();
        let pid = std::process::id();
        for (command, expected) in [
            ("save", json!({"ok": true})),
            ("unknown", json!({"ok": false})),
            ("copy", json!({"ok": false, "error": "menu item is disabled"})),
            ("print", json!({"ok": false, "error": "menu is temporarily unavailable"})),
            ("web submit", json!({"unconfirmed": true})),
        ] {
            let scoped = InvokeIn { surface: 42, command: command.into(), activation: None };
            for request in [Ask::Invoke(command.into()), Ask::InvokeIn(scoped.clone()), Ask::InvokeWindow(scoped)] {
                let reply = ask(pid, &request).expect("the socket replies");
                assert_eq!(serde_json::from_str::<Value>(&reply).unwrap(), expected, "{command}");
            }
        }
        assert_eq!(invoke_window_with_activation(pid, 42, "review", Some("menu-selection".into())), InWindow::Done(true));
        assert!(invoke(pid, "save-after-redraw"), "a busy app handled Save but the caller heard it failed");
    }

    #[test]
    fn a_sweep_keeps_live_state_and_names_without_a_process_id() {
        let dir = crate::test_dir::with_limit("sweep-", 107 - "/olo-menus-4294967295.sock".len());
        let state = dir.path().join(format!("olo-restore-{}.json", std::process::id()));
        std::fs::write(&state, "draft").unwrap();
        let unrelated = dir.path().join("olo-menus-4294967295.sock");
        let _listener = UnixListener::bind(&unrelated).unwrap();
        sweep(&state);
        assert_eq!(std::fs::read(&state).unwrap(), b"draft");
        assert!(UnixStream::connect(unrelated).is_ok());
    }

    /// An app moving whole replaces its process image before its move
    /// handler returns. The caller must already have the complete line.
    #[test]
    fn a_whole_app_replies_before_it_leaves() {
        use crate::moving::Moved;
        let Some((dir, mut app)) = socket_child(true) else {
            let _listener = listen(|query| {
                if let Query::Move(_, reply) = query {
                    reply.send(Moved { ok: true, error: None, pid: Some(std::process::id()) }).unwrap();
                    std::process::exit(0);
                }
            })
            .unwrap();
            println!("listening");
            // The parent keeps stdin open until the listener exits.
            std::io::stdin().read_line(&mut String::new()).unwrap();
            panic!("the caller left without a reply");
        };

        let deadline = Instant::now() + Duration::from_secs(60);
        let pid = app.id();
        let stdout = app.stdout.take().unwrap();
        let (ready, started) = mpsc::channel();
        std::thread::spawn(move || {
            if BufReader::new(stdout).lines().any(|l| l.unwrap().ends_with("listening")) {
                let _ = ready.send(());
            }
        });
        started.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the moving app did not start listening");
        let path = dir.path().join(format!("olo-menus-{pid}.sock"));
        let mut socket = UnixDeadlineStream::connect_until(&path, deadline).unwrap();
        socket.write_all(b"{\"move\":{}}\n").unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        // Child::wait closes stdin before reaping the process.
        let _stdin = app.stdin.take().unwrap();
        assert!(wait(&mut app, deadline).success());
        assert!(line.ends_with('\n'), "the app left without a complete line: {line:?}");
        assert_eq!(serde_json::from_str::<Moved>(&line).unwrap(), Moved { ok: true, error: None, pid: Some(pid) });
        sweep(&path);
        assert!(!path.exists(), "the old menu socket survived the sweep");
    }

    /// A socket answered for another program stops being answered when
    /// told: the helper that takes the socket again leaves no listening
    /// of its own behind, and the socket can be answered anew.
    #[test]
    fn a_served_socket_stops_when_told() {
        if !private_runtime() {
            return;
        }
        // (No process has this number: beyond the kernel's most.)
        let pid = 4_100_000_000 + std::process::id() % 100_000;
        let served = || Served { app_id: "test".into(), trees: Box::new(Vec::new), menus: Box::new(Vec::new), invoke: Box::new(|_| false) };
        let first = serve(pid, served()).expect("served");
        assert!(focus_tree(pid).unwrap().is_empty());
        assert!(answered(pid));
        assert_eq!(ask(pid, &Ask::Tree(true)).as_deref().map(str::trim), Some("[]"));
        first.stop();
        // (One not stopped is answered for good: 30 s is only a busy computer's.)
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while answered(pid) {
            assert!(std::time::Instant::now() < until, "still answered after it was stopped");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Taken again: answered again.
        let focused = || vec![WindowTree { title: "Inbox".into(), active: true, ..Default::default() }];
        let second = serve_with_focus(pid, served(), Some(Box::new(focused))).expect("served again");
        assert_eq!(focus_tree(pid).unwrap()[0].title, "Inbox");
        assert_eq!(ask(pid, &Ask::Tree(true)).as_deref().map(str::trim), Some("[]"));
        second.stop();
        let _ = std::fs::remove_file(socket_path(pid));
    }

    /// A served program takes its commands as the whole program's, and
    /// declines one window's, saying so: never done in whichever window.
    #[test]
    fn a_served_program_declines_one_windows_command() {
        if !private_runtime() {
            return;
        }
        let pid = 4_100_100_000 + std::process::id() % 100_000;
        let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = done.clone();
        let entry = Entry { path: vec!["File".into()], label: "Close".into(), command: "close".into(), keys: None, enabled: true, checked: false };
        let served = Served {
            app_id: "test".into(),
            trees: Box::new(Vec::new),
            menus: Box::new(move || vec![entry.clone()]),
            invoke: Box::new(move |_| {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            }),
        };
        let serving = serve(pid, served).expect("served");
        assert_eq!(invoke_window(pid, 5, "close"), InWindow::Unscoped, "one window's: declined");
        assert!(!invoke_in(pid, 5, "close"));
        assert_eq!(menus_window(pid, 5), InWindow::Unscoped, "one window's menus: declined");
        assert!(menus_in(pid, 5).is_none());
        assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing done for them");
        assert!(invoke(pid, "close"), "the whole program's: done");
        assert_eq!(menus(pid).map(|m| m.entries.len()), Some(1));
        assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 1);
        serving.stop();
        let _ = std::fs::remove_file(socket_path(pid));
    }

    /// A program older than the asks for one window alone (its socket
    /// reads the asks it knows, as `serve` before them did, and answers
    /// nothing to one it can't read) never takes a window's command: it's
    /// unanswered, and nothing is done; the whole program's still is.
    #[test]
    fn an_older_program_never_takes_a_windows_command() {
        use std::io::{BufRead as _, Write as _};
        if !private_runtime() {
            return;
        }
        let pid = 4_100_200_000 + std::process::id() % 100_000;
        let path = socket_path(pid);
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bound");
        let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = done.clone();
        let older = std::thread::spawn(move || {
            for s in listener.incoming().take(3).flatten() {
                let mut line = String::new();
                if std::io::BufReader::new(&s).read_line(&mut line).is_err() {
                    continue;
                }
                // (What it knew: a whole program's command, and one
                // window's as it read them then, the surface left out.)
                let known = ["\"invoke\"", "\"invoke_in\"", "\"menus_in\""].iter().any(|k| line.contains(k));
                if !known {
                    continue;
                }
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = (&s).write_all(b"{\"ok\":true}\n");
            }
        });
        assert_eq!(invoke_window(pid, 5, "close"), InWindow::Unanswered);
        assert_eq!(menus_window(pid, 5), InWindow::Unanswered);
        assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing done in any window");
        assert!(invoke(pid, "close"), "the whole program's: done");
        older.join().expect("the older program ends");
        assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(&path);
    }
}

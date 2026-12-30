//! Windows moved between the person's display and agent screens
//! (`olo-screen take` and `give`; the window menu's, Deskbar's and the
//! viewer's Move to Agent Screen and Move Windows to): the program keeps
//! running as it goes.
//!
//! - An app on Olo's kit is asked to go (`olo_kit::moving`): all of it
//!   re-executes there with its state, as for an upgrade; one window of
//!   several goes by a copy of the app started there with that window's
//!   state, where the app can (Tracker's folder windows; Terminal's).
//! - Any other program (Chrome, GTK, Qt, Electron) is moved by the
//!   olo-wlproxy that holds its connection (`control` there): told what a
//!   restart ends, then replayed on the other app_server, as across an
//!   upgrade. One window of several goes alone: the proxy gives it a
//!   connection of its own to the other app_server and the program's
//!   other windows stay where they are (`olo-wlproxy`'s `client::split`;
//!   every Chrome window and every Chrome app is one process, so without
//!   it lending one lent them all: Ben, 2026-12-02).
//!
//! The person's programs on a screen go back to their display when the
//! screen stops (`send_home`, from `screens::stop`), or ends without a
//! word (the proxy and the kit each notice).

use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashMap, HashSet},
    io::{BufRead, BufReader, Read as _, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use olo_kit::moving::{self, MoveTo};
use olo_kit::{tr, words};
use olo_protocol::{Client, Reply, Request, UnixDeadlineStream, WindowInfo};

use crate::screens::{CompositorClient, INVENTORY_TIMEOUT, Screen};

/// A display's session: the person's, or an agent screen's.
#[derive(Debug, Clone)]
pub struct Place {
    /// The screen's name; None for the person's display.
    pub screen: Option<String>,
    pub wayland_display: String,
    pub olo_socket: PathBuf,
    /// What a program there has in its environment (and doesn't).
    pub env: MoveTo,
}

impl Place {
    /// The person's own display: where this program runs, unless that's
    /// a screen.
    pub fn person() -> Result<Place, String> {
        if std::env::var_os("OLO_SCREEN").is_some() {
            return Err("this is an agent screen: windows are given to the person from their own display (olo-screen run from it)".into());
        }
        let display = std::env::var("WAYLAND_DISPLAY").map_err(|_| "not in the person's Olo session (WAYLAND_DISPLAY isn't set)")?;
        let socket = olo_protocol::socket_path().ok_or("not in the person's Olo session (OLO_SOCKET isn't set)")?;
        let mut env = MoveTo::default();
        env.set.push(("WAYLAND_DISPLAY".into(), display.clone()));
        env.set.push(("OLO_SOCKET".into(), socket.display().to_string()));
        env.set.push(("OLO_SESSION".into(), "1".into()));
        // What a screen gives its programs, as the person has it (or not).
        for key in ["OLO_SESSION_PID", "CHROME_CONFIG_HOME", "PULSE_SERVER", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"] {
            match std::env::var(key) {
                Ok(v) => env.set.push((key.into(), v)),
                Err(_) => env.unset.push(key.into()),
            }
        }
        env.unset.push("OLO_SCREEN".into());
        Ok(Place { screen: None, wayland_display: display, olo_socket: socket, env })
    }

    /// An agent screen, running.
    pub fn screen(s: &Screen) -> Place {
        let env = MoveTo { surface: None, set: s.env(), unset: vec!["DISPLAY".into()] };
        Place { screen: Some(s.name.clone()), wayland_display: s.wayland_display.clone(), olo_socket: s.olo_socket.clone(), env }
    }

    fn client(&self) -> Result<Client, String> {
        Client::connect_to(&self.olo_socket).map_err(|e| format!("{} isn't answering: {e}", self.describe()))
    }

    pub fn describe(&self) -> String {
        match &self.screen {
            Some(n) => format!("screen {n}"),
            None => "the person's display".into(),
        }
    }

    pub fn windows(&self) -> Result<Vec<WindowInfo>, String> {
        self.windows_within(INVENTORY_TIMEOUT)
    }

    /// Query this place's windows within a strict monotonic deadline (never
    /// hanging indefinitely if a screen's compositor stops answering — B.5).
    pub fn windows_within(&self, limit: Duration) -> Result<Vec<WindowInfo>, String> {
        self.windows_until(Instant::now() + limit)
    }

    fn windows_until(&self, deadline: Instant) -> Result<Vec<WindowInfo>, String> {
        match self.request_until(&Request::ListWindows, deadline)? {
            Reply::Windows { windows } => Ok(windows),
            other => Err(format!("unexpected reply {other:?}")),
        }
    }

    fn request_until(&self, request: &Request, deadline: Instant) -> Result<Reply, String> {
        crate::screens::request_unix_until(&self.olo_socket, request, deadline)
    }

    pub fn request(&self, r: &Request) -> Result<Reply, String> {
        self.client()?.request(r).map_err(|e| e.to_string())
    }

    /// Its app_server's socket for programs that come through a proxy.
    fn proxied(&self) -> PathBuf {
        let name = Path::new(&self.wayland_display).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        olo_xdg::legacy::runtime_file(&crate::screens::xdg_runtime_dir(), &format!("olo-{name}-proxied"))
    }
}

// ---- olo-wlproxy's control sockets ----------------------------------------

/// Every running olo-wlproxy's control socket (its pid's process alive).
fn proxies() -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(crate::screens::xdg_runtime_dir()) else { return Vec::new() };
    let mut out: Vec<PathBuf> = dir
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix("olo-wlproxy-").and_then(|n| n.strip_suffix(".sock")).and_then(|p| p.parse::<u32>().ok()).is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
        })
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// A request to a proxy, and its answer's lines (to the empty line that
/// ends a list, or the one line of anything else).
fn tell(proxy: &Path, line: &str, deadline: Instant) -> Result<Vec<String>, String> {
    const MAX_LIST_REPLY: u64 = 1024 * 1024;
    let until = deadline.min(Instant::now() + Duration::from_secs(2));
    let mut stream = UnixDeadlineStream::connect_until(proxy, until).map_err(|e| format!("olo-wlproxy at {}: {e}", proxy.display()))?;
    writeln!(stream, "{line}").map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream).take(MAX_LIST_REPLY);
    let list = line == "list";
    let mut out = Vec::new();
    loop {
        let mut reply = String::new();
        reader.read_line(&mut reply).map_err(|e| e.to_string())?;
        if reply.ends_with('\n') {
            reply.pop();
            if reply.ends_with('\r') {
                reply.pop();
            }
            if list && reply.is_empty() {
                break;
            }
        } else if list {
            return Err("incomplete Wayland proxy list".into());
        } else if reply.is_empty() {
            break;
        }
        out.push(reply);
        if !list {
            break;
        }
    }
    reader.get_ref().get_ref().check_deadline().map_err(|e| e.to_string())?;
    Ok(out)
}

/// Each proxy gets a share of the time left when its turn begins.
fn proxy_attempts(deadline: Instant) -> impl Iterator<Item = (PathBuf, Instant)> {
    let mut candidates = proxies().into_iter();
    std::iter::from_fn(move || {
        let count = u32::try_from(candidates.len()).unwrap_or(u32::MAX);
        let proxy = candidates.next()?;
        let now = Instant::now();
        let remaining = deadline.checked_duration_since(now)?;
        Some((proxy, now + remaining / count))
    })
}

/// The proxy that has program `pid`'s connection.
fn proxy_of(pid: u32, deadline: Instant) -> Result<Option<PathBuf>, Refusal> {
    let pid = pid.to_string();
    let mut silent = false;
    for (proxy, until) in proxy_attempts(deadline) {
        match tell(&proxy, "list", until) {
            Ok(lines) if lines.iter().any(|line| line.split(' ').next() == Some(&pid)) => return Ok(Some(proxy)),
            Err(_) if Instant::now() >= until => silent = true,
            _ => {}
        }
    }
    if silent || Instant::now() >= deadline { Err(Refusal::ProxySilent) } else { Ok(None) }
}

/// Finds the proxy and its protocol version once. Each call moves the
/// named surface, or all of the program on `from` if no surface is named.
fn proxy_mover(pid: u32, from: &Place, to: &Place, missing: Refusal, deadline: Instant) -> Result<impl Fn(Option<u32>) -> Result<(), Refusal>, Refusal> {
    let move_time = (deadline.saturating_duration_since(Instant::now()) / 2).min(Duration::from_secs(1));
    let proxy = proxy_of(pid, deadline - move_time)?.ok_or(missing)?;
    let version = proxy_version(&proxy, deadline)?;
    let byte_paths = version >= olo_protocol::wlproxy::BYTE_PATH_VERSION;
    let encode = |path: PathBuf| {
        if byte_paths { Ok(olo_protocol::wlproxy::encode_path(&path)) } else { olo_protocol::wlproxy::legacy_path(&path).map(str::to_owned).ok_or(Refusal::OldProxy) }
    };
    let to = encode(to.proxied())?;
    let from = (version >= 2).then(|| encode(from.proxied())).transpose()?;
    let command = if byte_paths { "move-v4" } else { "move" };
    Ok(move |surface| {
        let line = match (surface, &from) {
            (None, Some(from)) => format!("{command} {pid} {to} * {from}"),
            (None, None) => format!("{command} {pid} {to}"),
            (Some(surface), Some(from)) => format!("{command} {pid} {to} {surface} {from}"),
            (Some(_), None) => return Err(Refusal::OldProxy),
        };
        match tell(&proxy, &line, deadline)?.first().map(String::as_str) {
            Some("ok") => Ok(()),
            Some(e) => {
                let reason = e.strip_prefix("error: ").unwrap_or(e);
                Err(if reason.trim().is_empty() { Refusal::ProxySilent } else { Refusal::Reported(reason.to_owned()) })
            }
            None => Err(Refusal::ProxySilent),
        }
    })
}

fn proxy_version(proxy: &Path, deadline: Instant) -> Result<u32, String> {
    Ok(tell(proxy, "version", deadline)?.first().and_then(|line| line.strip_prefix("ok ")).and_then(|version| version.parse().ok()).unwrap_or(1))
}

// ---- Moving ----------------------------------------------------------------

/// A program's windows that went, and where they are now.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Went {
    /// The program, and the process showing it there (the same, or a
    /// copy of a kit app holding one window).
    pub pid: u32,
    pub now: u32,
    pub app_id: String,
    /// Its windows there, by their ids on that display.
    pub windows: Vec<u64>,
    /// How: "kit" (re-executed there), "copy" (a window by a copy of the
    /// app), "proxy" (its connection replayed there, or for one window
    /// of several a connection of the window's own).
    pub how: &'static str,
    /// An optional note about how the program moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Workspace placement errors for windows that reached their destination.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_placed: Vec<NotPlaced>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct NotPlaced {
    pub window: u64,
    pub why: String,
    /// A later window list confirmed that the arrival is gone.
    #[serde(skip)]
    pub(crate) confirmed_absent: bool,
}

/// What didn't go, and why.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Stayed {
    pub window: u64,
    pub app_id: String,
    pub why: String,
    /// Stable for agents. Apps, the proxy and the OS supply their own text without a code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

#[derive(Clone)]
enum Refusal {
    NotThroughOlo,
    NoAnswer,
    ProxySilent,
    UnknownProgram,
    NoReason,
    OneWindow,
    OldProxy,
    NotArrived,
    PartialArrival,
    Reported(String),
}

impl From<String> for Refusal {
    fn from(error: String) -> Self {
        Self::Reported(error)
    }
}

impl Refusal {
    fn report(self, window: u64, app_id: &str, to: &Place, entries: &OnceCell<Vec<olo_xdg::desktop_entry::DesktopEntry>>) -> Stayed {
        let app = || {
            if let Some((name, _)) = olo_xdg::apps::our_app(app_id) {
                return words::of_text(name);
            }
            if !app_id.is_empty()
                && let Some(entry) = olo_xdg::desktop_entry::find_among(entries.get_or_init(olo_xdg::desktop_entry::all), app_id)
                && !entry.name.is_empty()
            {
                return entry.name.clone().into();
            }
            tr!("This app").into()
        };
        let (code, why) = match self {
            Self::NotThroughOlo => (Some("not_through_olo"), tr!("{} can’t move as it is running now. Quit it and open it again from Deskbar.", app())),
            Self::NoAnswer | Self::ProxySilent => {
                let code = if matches!(self, Self::NoAnswer) { "no_answer" } else { "proxy_silent" };
                (Some(code), tr!("{} didn’t answer. Try again, or quit it and open it again.", app()))
            }
            Self::UnknownProgram => (Some("unknown_program"), tr!("Agent Screens couldn’t tell which app that window belongs to.").to_owned()),
            Self::NoReason => (Some("no_reason"), tr!("{} refused the move and gave no reason.", app())),
            Self::OneWindow => (Some("one_window"), tr!("{} can’t move one window on its own. Move all its windows together.", app())),
            Self::OldProxy => (Some("old_proxy"), tr!("{} needs a restart. After that you can move the window on its own.", app())),
            Self::PartialArrival => (Some("not_arrived"), tr!("A window from {} hasn’t opened at the destination yet.", app())),
            Self::NotArrived => {
                let why = if to.screen.is_some() {
                    tr!("{} was sent to the agent screen but hasn’t opened a window there yet.", app())
                } else {
                    tr!("{} was sent to the desktop but hasn’t opened a window there yet.", app())
                };
                (Some("not_arrived"), why)
            }
            Self::Reported(why) => (None, why),
        };
        Stayed { window, app_id: app_id.to_owned(), why, code }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Outcome {
    pub went: Vec<Went>,
    pub stayed: Vec<Stayed>,
}

/// How long the windows have to come up on the other display.
const ARRIVE: Duration = Duration::from_secs(15);
/// Time for the two inventories and all move requests, before waiting for arrivals.
const DISPATCH: Duration = Duration::from_secs(15);

/// Move the windows `ids` (on `from`) to `to`. An app all of whose
/// windows there are going goes whole; one keeping some sends the others
/// alone: a kit app by a copy of itself, where it can; another program
/// by a connection of the window's own.
pub fn move_windows(from: &Place, ids: &[u64], to: &Place) -> Result<Outcome, String> {
    let deadline = Instant::now() + DISPATCH;
    let all = from.windows_until(deadline).map_err(|why| format!("{}: {why}", from.describe()))?;
    move_listed_windows(from, &all, ids, to, deadline)
}

fn move_listed_windows(from: &Place, all: &[WindowInfo], ids: &[u64], to: &Place, deadline: Instant) -> Result<Outcome, String> {
    let mut by_pid: BTreeMap<u32, Vec<&WindowInfo>> = BTreeMap::new();
    let mut out = Outcome::default();
    // Look up desktop entries only for a refusal from a program outside Olo.
    let entries = OnceCell::new();
    let stayed = |w: &WindowInfo, reason: Refusal| reason.report(w.id, &w.app_id, to, &entries);
    let mut seen = HashSet::new();
    for id in ids.iter().filter(|&&id| seen.insert(id)) {
        let Some(w) = all.iter().find(|w| w.id == *id) else { return Err(format!("{} has no window {id}", from.describe())) };
        match w.pid {
            Some(pid) if w.kept => by_pid.entry(pid as u32).or_default().push(w),
            Some(_) => out.stayed.push(stayed(w, Refusal::NotThroughOlo)),
            None => out.stayed.push(stayed(w, Refusal::UnknownProgram)),
        }
    }
    if by_pid.is_empty() {
        return Ok(out);
    }
    // A program may already have windows at the destination.
    let before: HashSet<_> = to.windows_until(deadline).map_err(|why| format!("{}: {why}", to.describe()))?.into_iter().map(|w| (w.id, w.pid)).collect();
    let mut waiting: Vec<(Went, usize)> = Vec::new();
    for (pid, going) in by_pid {
        let theirs: Vec<&WindowInfo> = all.iter().filter(|w| w.pid == Some(pid as i32)).collect();
        let whole = theirs.iter().all(|t| going.iter().any(|g| g.id == t.id));
        let app_id = going[0].app_id.clone();
        // The whole app if all of it goes (unless it's part of the desktop
        // there, as Tracker is), else window by window.
        let asks: Vec<_> = whole.then_some(None).into_iter().chain(going.iter().copied().map(Some)).collect();
        let mut by_proxy = None;
        let mut first_probe = true;
        for (k, &window) in asks.iter().enumerate() {
            let surface = match window {
                Some(w) => {
                    let Some(surface) = w.surface else {
                        out.stayed.push(stayed(w, Refusal::OneWindow));
                        continue;
                    };
                    Some(surface)
                }
                None => None,
            };
            let first = std::mem::replace(&mut first_probe, false);
            let answer = moving::ask_until_in(pid, &MoveTo { surface, ..to.env.clone() }, deadline, crate::screens::private_runtime_dir().as_deref());
            if answer.ok {
                let now = answer.pid.unwrap_or(pid);
                let how = if now == pid { "kit" } else { "copy" };
                // A copy takes one window. When the original app moves
                // after earlier copies or refusals, count only the requests left.
                let expect = if now != pid {
                    1
                } else if window.is_none() {
                    going.len()
                } else {
                    asks.len() - k
                };
                waiting.push((Went { pid, now, app_id: app_id.clone(), windows: Vec::new(), how, note: None, not_placed: Vec::new() }, expect));
                if now == pid {
                    break;
                }
                continue;
            }
            let silent = answer.error.as_deref() == Some(moving::NO_ANSWER);
            if answer.error.as_deref() == Some(moving::NOT_KIT) || silent {
                if first && Instant::now() < deadline {
                    let socket = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock")).exists();
                    by_proxy = Some((k, if socket && silent { Refusal::NoAnswer } else { Refusal::NotThroughOlo }));
                } else {
                    // Keep any earlier replies and report every window left when
                    // the socket stops answering or the dispatch budget runs out.
                    let why = if silent { Refusal::NoAnswer } else { Refusal::NotThroughOlo };
                    out.stayed.extend(asks[k..].iter().flatten().map(|w| stayed(w, if w.surface.is_some() { why.clone() } else { Refusal::OneWindow })));
                }
                break;
            }
            // The whole app refused: one window at a time, next.
            if let Some(w) = window {
                let why = answer.error.filter(|e| !e.trim().is_empty()).map_or(Refusal::NoReason, Refusal::Reported);
                out.stayed.push(stayed(w, why));
            }
        }
        if let Some((first, missing)) = by_proxy {
            // Windows without a surface before this probe already have a report.
            let going = &going[first..];
            let proxy = OnceCell::new();
            let move_one = |surface| {
                if Instant::now() >= deadline {
                    return Err(Refusal::ProxySilent);
                }
                match proxy.get_or_init(|| proxy_mover(pid, from, to, missing.clone(), deadline)) {
                    Ok(send) => send(surface),
                    Err(why) => Err(why.clone()),
                }
            };
            let mut moved_app = &app_id;
            let mut moved = 0;
            if whole {
                match move_one(None) {
                    Ok(()) => moved = going.len(),
                    Err(why) => out.stayed.extend(going.iter().map(|w| stayed(w, why.clone()))),
                }
            } else {
                for &w in going {
                    match w.surface.ok_or(Refusal::OneWindow).and_then(|surface| move_one(Some(surface))) {
                        Ok(()) => {
                            if moved == 0 {
                                moved_app = &w.app_id;
                            }
                            moved += 1;
                        }
                        Err(why) => out.stayed.push(stayed(w, why)),
                    }
                }
            }
            if moved > 0 {
                waiting.push((Went { pid, now: pid, app_id: moved_app.clone(), windows: Vec::new(), how: "proxy", note: None, not_placed: Vec::new() }, moved));
            }
        }
    }
    let until = Instant::now() + ARRIVE;
    while !waiting.is_empty() && Instant::now() < until {
        if let Ok(there) = to.windows_until(until) {
            let mut done = true;
            for (went, expect) in &mut waiting {
                // An ID with no original PID could still be the same window.
                went.windows = there.iter().filter(|w| w.pid == Some(went.now as i32) && !before.contains(&(w.id, w.pid)) && !before.contains(&(w.id, None))).map(|w| w.id).collect();
                done &= went.windows.len() >= *expect;
            }
            if done {
                break;
            }
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100).min(remaining));
    }
    for (went, expected) in waiting {
        if went.windows.len() < expected {
            // A new process can assign different surface IDs. Report the
            // number still missing without guessing which source IDs they had.
            let why = if went.windows.is_empty() { Refusal::NotArrived } else { Refusal::PartialArrival };
            out.stayed.extend(std::iter::repeat_n(why.report(0, &went.app_id, to, &entries), expected - went.windows.len()));
        }
        out.went.push(went);
    }
    Ok(out)
}

/// Screen `s`'s windows (`ids`; None, all it can give) to the person's
/// display, onto its workspace `index` (from 0) of `output` (the active
/// display when None). With only an output, use its current workspace.
pub fn give(s: &Screen, ids: Option<Vec<u64>>, index: Option<u32>, output: Option<String>) -> Result<Outcome, String> {
    let person = Place::person()?;
    // Check the destination before any program leaves the screen. Placement
    // can still fail after a move if the display goes away in the meantime.
    let index = if index.is_some() || output.is_some() {
        let reply = person.request_until(&Request::Workspaces, Instant::now() + INVENTORY_TIMEOUT)?;
        let Reply::Workspaces { count, current, displays } = reply else { return Err(format!("unexpected reply {reply:?}")) };
        let current = match output.as_deref() {
            Some(name) => displays.iter().find(|d| d.output == name).ok_or_else(|| format!("no display named {name:?}"))?.current,
            None => current,
        };
        let requested = index.unwrap_or(current);
        if requested >= count {
            return Err(format!("workspace {} is outside the desktop's {count} workspaces", u64::from(requested) + 1));
        }
        Some(requested)
    } else {
        None
    };
    let from = Place::screen(s);
    let deadline = Instant::now() + DISPATCH;
    let all = from.windows_until(deadline).map_err(|why| format!("{}: {why}", from.describe()))?;
    let ids = match ids.filter(|i| !i.is_empty()) {
        Some(ids) => ids,
        None => movable(&all),
    };
    if ids.is_empty() {
        return Err(format!("screen {} has no windows to give", s.name));
    }
    let mut outcome = move_listed_windows(&from, &all, &ids, &person, deadline)?;
    if let Some(index) = index
        && outcome.went.iter().any(|went| !went.windows.is_empty())
    {
        place_on_workspace(&person, index, output, &mut outcome.went);
    }
    Ok(outcome)
}

fn workspace_windows(compositor: &mut CompositorClient) -> Result<HashMap<u64, Option<i32>>, String> {
    match compositor.request(&Request::ListWindows)? {
        Reply::Windows { windows } => Ok(windows.into_iter().map(|w| (w.id, w.pid)).collect()),
        Reply::Error { message } => Err(message),
        other => Err(format!("unexpected reply {other:?}")),
    }
}

fn window_absent(windows: &HashMap<u64, Option<i32>>, id: u64, expected_pid: i32) -> bool {
    windows.get(&id).is_none_or(|pid| pid.is_some_and(|pid| pid != expected_pid))
}

fn place_on_workspace(person: &Place, index: u32, output: Option<String>, arrivals: &mut [Went]) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let connected = CompositorClient::connect_until(&person.olo_socket, deadline).and_then(|mut compositor| {
        let windows = workspace_windows(&mut compositor)?;
        Ok((compositor, windows))
    });
    let (mut placement, initial) = match connected {
        Ok((compositor, windows)) => (Ok(compositor), Some(windows)),
        Err(why) => (Err(why), None),
    };
    let mut recheck = false;
    for went in &mut *arrivals {
        for &id in &went.windows {
            let (why, confirmed_absent) = match &mut placement {
                _ if initial.as_ref().is_some_and(|windows| window_absent(windows, id, went.now as i32)) => ("window is no longer on the desktop".into(), true),
                _ if initial.as_ref().is_some_and(|windows| windows.get(&id) == Some(&None)) => ("window owner could not be verified".into(), false),
                Ok(compositor) => match compositor.request(&Request::MoveToWorkspace { id, index, output: output.clone() }) {
                    Ok(Reply::Ok) => continue,
                    Ok(Reply::Error { message }) => {
                        recheck = true;
                        (message, false)
                    }
                    Ok(other) => {
                        recheck = true;
                        (format!("unexpected reply {other:?}"), false)
                    }
                    Err(why) => {
                        placement = Err(why.clone());
                        (why, false)
                    }
                },
                Err(why) => (why.clone(), false),
            };
            tracing::warn!(window = id, %why, "could not place moved window on its requested workspace");
            went.not_placed.push(NotPlaced { window: id, why, confirmed_absent });
        }
    }
    if recheck
        && let Ok(mut compositor) = placement
        && let Ok(windows) = workspace_windows(&mut compositor)
    {
        for went in arrivals {
            for failure in &mut went.not_placed {
                failure.confirmed_absent |= window_absent(&windows, failure.window, went.now as i32);
            }
        }
    }
}

/// The person's display-workspaces, as Deskbar names them ("D1 Workspace
/// 2" among several displays), each with its display (connector) and
/// index: where windows can be given.
pub fn person_workspaces() -> Result<Vec<(String, u32, String)>, String> {
    let person = Place::person()?;
    let mut compositor = CompositorClient::connect_until(&person.olo_socket, Instant::now() + INVENTORY_TIMEOUT)?;
    let count = match compositor.request(&Request::Workspaces)? {
        Reply::Workspaces { count, .. } => count,
        Reply::Error { message } => return Err(message),
        _ => 1,
    };
    let outputs = match compositor.request(&Request::Outputs)? {
        Reply::Outputs { outputs } => outputs,
        Reply::Error { message } => return Err(message),
        _ => Vec::new(),
    };
    let mut displays: Vec<&olo_protocol::OutputInfo> = outputs.iter().filter(|o| o.in_desktop()).collect();
    displays.sort_by_key(|o| o.position);
    let mut out = Vec::new();
    for d in displays {
        let number = olo_protocol::display_number(&outputs, &d.name);
        for n in 0..count.clamp(1, 9) {
            out.push((d.name.clone(), n, olo_protocol::workspace_name(number, n)));
        }
    }
    Ok(out)
}

/// The windows on a screen the person can be given: every window there
/// but the screen's own (Deskbar and the desktop are layers, not listed).
pub fn movable(windows: &[WindowInfo]) -> Vec<u64> {
    windows.iter().filter(|w| w.kept && w.pid.is_some()).map(|w| w.id).collect()
}

/// Before screen `s` stops: the person's programs on it back to their
/// display (each proxy's that came from it; each kit app that remembers
/// a home), and a moment for them to go, strictly bounded by a monotonic
/// deadline so a wedged compositor never stalls `NAME.lifecycle.lock` (B.5).
pub fn send_home(s: &Screen) {
    let began = Instant::now();
    let deadline = began + Duration::from_secs(3);
    let proxy_deadline = began + Duration::from_millis(1500);
    let place = Place::screen(s);
    let from = place.proxied();
    let legacy_home = olo_protocol::wlproxy::legacy_path(&from).map(|path| format!("home {path}"));
    let byte_home = legacy_home.is_none().then(|| format!("home-v4 {}", olo_protocol::wlproxy::encode_path(&from)));
    for (proxy, until) in proxy_attempts(proxy_deadline) {
        if let Some(home) = &legacy_home {
            let _ = tell(&proxy, home, until);
        } else if proxy_version(&proxy, until).is_ok_and(|version| version >= olo_protocol::wlproxy::BYTE_PATH_VERSION)
            && let Some(home) = &byte_home
        {
            let _ = tell(&proxy, home, until);
        }
    }
    if Instant::now() >= deadline {
        return;
    }
    let windows = place.windows_until(deadline.min(Instant::now() + Duration::from_millis(800))).unwrap_or_default();
    let mut pids: Vec<u32> = windows.iter().filter_map(|w| w.pid).map(|p| p as u32).collect();
    pids.sort_unstable();
    pids.dedup();
    let homes: Vec<(u32, MoveTo)> = pids.into_iter().take_while(|_| Instant::now() < deadline).filter_map(|pid| Some((pid, home_of(pid)?))).collect();
    if homes.is_empty() {
        return;
    }
    for (pid, home) in &homes {
        if Instant::now() >= deadline {
            break;
        }
        let answer = moving::ask_until_in(*pid, home, deadline, crate::screens::private_runtime_dir().as_deref());
        if !answer.ok {
            tracing::warn!("pid {pid} didn't go back to the person's display: {}", answer.error.unwrap_or_default());
        }
    }
    // (Gone from the screen, or until the overall deadline.)
    while Instant::now() < deadline {
        let Ok(left) = place.windows_until(deadline.min(Instant::now() + Duration::from_millis(500))) else {
            break;
        };
        if !left.iter().any(|w| w.pid.is_some_and(|p| homes.iter().any(|(h, _)| *h == p as u32))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Where kit app `pid` came from, if it's the person's on a screen (its
/// environment's `OLO_HOME`).
fn home_of(pid: u32) -> Option<MoveTo> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let value = environ.split(|b| *b == 0).find_map(|kv| kv.strip_prefix(format!("{}=", moving::HOME).as_bytes()))?;
    serde_json::from_slice(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{
        os::unix::{
            net::{UnixListener, UnixStream},
            process::CommandExt as _,
        },
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
    };

    fn isolated_move(name: &str, test: impl FnOnce(PathBuf) + Send + 'static) {
        if crate::private_test_process_with(name, "mv-", |cmd| {
            cmd.env("XDG_RUNTIME_DIR", "screens/runtime").env("WAYLAND_DISPLAY", "person").env(olo_protocol::SOCKET_ENV, "person");
        }) {
            return;
        }
        assert_eq!(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), Some(std::ffi::OsStr::new("screens/runtime")));
        assert_eq!(std::env::var_os(olo_protocol::SOCKET_ENV).as_deref(), Some(std::ffi::OsStr::new("person")));
        crate::screens::keep_in_test_folders("screens".into());
        crate::test_wait::guarded(move || test(PathBuf::from(".")));
    }

    fn serve(path: &Path, mut answer: impl FnMut(&str) -> String + Send + 'static) -> JoinHandle<()> {
        serve_requests(path, move |_, line| Some(answer(line)))
    }

    fn serve_requests(path: &Path, mut answer: impl FnMut(usize, &str) -> Option<String> + Send + 'static) -> JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        thread::spawn(move || {
            for connection in 0.. {
                let (peer, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&peer);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                while let Some(reply) = answer(connection, line.trim_end()) {
                    (&peer).write_all(reply.as_bytes()).unwrap();
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                }
            }
        })
    }

    fn window(id: u64, pid: u32, surface: Option<u32>) -> Value {
        json!({"id": id, "app_id": "olo.tracker", "title": "Project", "pid": pid, "surface": surface, "workspace": 0, "minimized": false, "focused": false, "kept": true})
    }

    fn list_windows(dir: &Path, name: &str, mut windows: impl FnMut() -> Vec<Value> + Send + 'static) -> (Place, JoinHandle<()>) {
        let place = Place { screen: Some(name.into()), wayland_display: name.into(), olo_socket: dir.join(name), env: MoveTo::default() };
        let worker = serve(&place.olo_socket, move |line| {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
            format!("{}\n", json!({"type": "windows", "windows": windows()}))
        });
        (place, worker)
    }

    fn stop_server(path: &Path, worker: JoinHandle<()>) {
        drop(UnixStream::connect(path).unwrap());
        worker.join().unwrap();
    }

    #[test]
    fn recorder_cluster_proxy_list_requires_a_complete_bounded_reply() {
        isolated_move(concat!(module_path!(), "::recorder_cluster_proxy_list_requires_a_complete_bounded_reply"), |_| {
            let mut refused = Vec::new();
            let oversized = format!("42 {}\n\n", "x".repeat(2 * 1024 * 1024));
            for reply in ["42 -\n", oversized.as_str(), "42 -\n\n"] {
                let listener = UnixListener::bind("fixture-list.sock").unwrap();
                thread::scope(|scope| {
                    scope.spawn(move || {
                        let (peer, _) = listener.accept().unwrap();
                        peer.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut request = String::new();
                        BufReader::new(&peer).read_line(&mut request).unwrap();
                        assert_eq!(request, "list\n");
                        let _ = (&peer).write_all(reply.as_bytes());
                    });
                    refused.push(tell(Path::new("fixture-list.sock"), "list", Instant::now() + Duration::from_secs(2)).is_err());
                });
                std::fs::remove_file("fixture-list.sock").unwrap();
            }
            assert_eq!(refused, [true, true, false]);
        });
    }

    #[test]
    fn recorder_cluster_proxy_move_and_home_reach_the_responsive_socket() {
        isolated_move(concat!(module_path!(), "::recorder_cluster_proxy_move_and_home_reach_the_responsive_socket"), |_| {
            use std::sync::mpsc;
            let mut children = (0..2).map(|_| std::process::Command::new("/usr/bin/sleep").arg("30").spawn().unwrap()).collect::<Vec<_>>();
            let pid = std::process::id();
            let mut proxy_paths =
                children.iter().map(std::process::Child::id).chain(std::iter::once(pid)).map(|id| crate::screens::xdg_runtime_dir().join(format!("olo-wlproxy-{id}.sock"))).collect::<Vec<_>>();
            proxy_paths.sort();
            let (healthy, silent) = proxy_paths.split_last().unwrap();
            let _silent = silent.iter().map(|path| UnixListener::bind(path).unwrap()).collect::<Vec<_>>();
            let (requests, observed) = mpsc::channel();
            let server = serve(healthy, move |request| match request {
                "list" => format!("{pid} -\n\n"),
                "version" => "ok 3\n".into(),
                other => {
                    requests.send(other.to_owned()).unwrap();
                    "ok\n".into()
                }
            });
            let from = Place { screen: Some("qa".into()), wayland_display: "screen".into(), olo_socket: "absent.sock".into(), env: MoveTo::default() };
            let to = Place { screen: None, wayland_display: "person".into(), olo_socket: "person".into(), env: MoveTo::default() };
            let moved = proxy_mover(pid, &from, &to, Refusal::NotThroughOlo, Instant::now() + Duration::from_secs(1)).is_ok_and(|move_program| move_program(None).is_ok());
            send_home(&fixture_screen(&from));
            stop_server(healthy, server);
            for child in &mut children {
                child.kill().unwrap();
                child.wait().unwrap();
            }
            let requests = observed.try_iter().collect::<Vec<_>>();
            let moved = moved && requests.iter().any(|line| line.starts_with("move "));
            let went_home = requests.iter().any(|line| line.starts_with("home "));
            assert_eq!((moved, went_home), (true, true), "the responsive proxy missed Move or Home");
        });
    }

    #[test]
    fn capture_cluster_move_uses_lossless_paths_only_with_a_capable_proxy() {
        isolated_move(concat!(module_path!(), "::capture_cluster_move_uses_lossless_paths_only_with_a_capable_proxy"), |_| {
            use std::sync::{atomic::AtomicU32, mpsc};
            let pid = std::process::id();
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-wlproxy-{pid}.sock"));
            let (moved, received) = mpsc::channel();
            let version = Arc::new(AtomicU32::new(4));
            let reported = version.clone();
            let worker = serve(&path, move |line| match line {
                "list" => format!("{pid} -\n\n"),
                "version" => format!("ok {}\n", reported.load(Ordering::Relaxed)),
                _ => {
                    moved.send(line.to_owned()).unwrap();
                    "ok\n".to_owned()
                }
            });
            let from = Place { screen: None, wayland_display: "first display".into(), olo_socket: "from.sock".into(), env: MoveTo::default() };
            let to = Place { screen: None, wayland_display: "next display".into(), olo_socket: "to.sock".into(), env: MoveTo::default() };
            let deadline = || Instant::now() + Duration::from_secs(3);
            proxy_mover(pid, &from, &to, Refusal::NotThroughOlo, deadline()).ok().unwrap()(Some(7)).ok().unwrap();
            let request = received.recv_timeout(Duration::from_secs(1)).unwrap();
            let fields: Vec<_> = request.split(' ').collect();
            let [verb, _, destination, selector, source] = fields.as_slice() else { panic!("unexpected move: {request}") };
            assert_eq!((*verb, *selector), ("move-v4", "7"));
            assert_eq!(olo_protocol::wlproxy::decode_path(destination), Some(to.proxied()));
            assert_eq!(olo_protocol::wlproxy::decode_path(source), Some(from.proxied()));
            version.store(3, Ordering::Relaxed);
            assert!(matches!(proxy_mover(pid, &from, &to, Refusal::NotThroughOlo, deadline()), Err(Refusal::OldProxy)));
            assert!(received.try_recv().is_err());
            let plain_to = Place { wayland_display: "another".into(), ..to };
            let plain_from = Place { wayland_display: "initial".into(), ..from };
            proxy_mover(pid, &plain_from, &plain_to, Refusal::NotThroughOlo, deadline()).ok().unwrap()(Some(7)).ok().unwrap();
            assert_eq!(received.recv_timeout(Duration::from_secs(1)).unwrap(), format!("move {pid} {} 7 {}", plain_to.proxied().display(), plain_from.proxied().display()));
            stop_server(&path, worker);
        });
    }

    fn kit_surface(line: &str) -> Option<u64> {
        let request: Value = serde_json::from_str(line).unwrap();
        request.get("move").unwrap()["surface"].as_u64()
    }

    fn fixture_screen(from: &Place) -> Screen {
        Screen {
            name: "test".into(),
            wayland_display: from.wayland_display.clone(),
            olo_socket: from.olo_socket.clone(),
            pid: 0,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: 0,
            launch_token: None,
            bus: None,
            a11y: None,
        }
    }

    #[test]
    fn a_move_uses_the_private_screen_registry_and_profile() {
        if crate::private_test_process_with(concat!(module_path!(), "::a_move_uses_the_private_screen_registry_and_profile"), "mv-roots-", |cmd| {
            let private = cmd.get_current_dir().unwrap().to_owned();
            cmd.env("XDG_RUNTIME_DIR", private).env_remove("OLO_SCREENS_STATE");
        }) {
            return;
        }
        assert_eq!(std::env::var_os("XDG_RUNTIME_DIR").unwrap(), std::env::current_dir().unwrap().into_os_string());
        crate::screens::keep_in_test_folders("screens".into());
        crate::test_wait::guarded(|| {
            let pid = std::process::id();
            let (from, source) = list_windows(Path::new("."), "source", move || vec![window(1, pid, Some(41))]);
            let (to, target) = list_windows(Path::new("."), "target", Vec::new);
            let (sent, requests) = std::sync::mpsc::channel();
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let kit = serve(&path, move |line| {
                let request: Value = serde_json::from_str(line).unwrap();
                sent.send(serde_json::from_value::<MoveTo>(request["move"].clone()).unwrap()).unwrap();
                format!("{}\n", json!({"ok": false, "error": "fixture refused"}))
            });
            move_windows(&from, &[1], &Place::screen(&fixture_screen(&to))).unwrap();
            stop_server(&from.olo_socket, source);
            stop_server(&to.olo_socket, target);
            stop_server(&path, kit);
            let env = requests.try_recv().expect("the app in the private registry never received its window").set;
            assert!(env.contains(&("CHROME_CONFIG_HOME".into(), "screens/state/screens/test".into())));
            assert!(env.contains(&("PULSE_SERVER".into(), "unix:screens/runtime/olo-screens/no-sound".into())));
        });
    }

    #[test]
    fn screen_and_place_listings_bound_a_silent_compositor() {
        isolated_move("moving::tests::screen_and_place_listings_bound_a_silent_compositor", |dir| {
            let mut outcomes = Vec::new();
            for direct in [true, false] {
                let from = Place { screen: Some("source".into()), wayland_display: "source".into(), olo_socket: dir.join(if direct { "direct" } else { "place" }), env: MoveTo::default() };
                let listener = UnixListener::bind(&from.olo_socket).unwrap();
                let server = thread::spawn(move || {
                    let (peer, _) = listener.accept().unwrap();
                    peer.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
                    let mut peer = BufReader::new(peer);
                    let mut line = String::new();
                    peer.read_line(&mut line).unwrap();
                    assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::ListWindows);
                    peer.get_mut().read(&mut [0]).ok() == Some(0)
                });
                let result = if direct { fixture_screen(&from).windows() } else { from.windows() };
                outcomes.push((direct, server.join().unwrap(), result.unwrap_err()));
            }
            assert!(outcomes.iter().all(|(_, closed, error)| *closed && error.contains("compositor request timed out")), "{outcomes:?}");
        });
    }

    #[test]
    fn workspace_inventory_shares_one_compositor_deadline() {
        isolated_move("moving::tests::workspace_inventory_shares_one_compositor_deadline", |_| {
            let person = Place::person().unwrap();
            let (_release, hold) = std::sync::mpsc::channel::<()>();
            let (sent, requests) = std::sync::mpsc::channel();
            let worker = serve_requests(&person.olo_socket, move |_, line| {
                let request = serde_json::from_str::<Request>(line).unwrap();
                sent.send(request.clone()).unwrap();
                let _ = hold.recv_timeout(Duration::from_millis(1300));
                match request {
                    Request::Workspaces => Some(format!("{}\n", json!({"type": "workspaces", "current": 0, "count": 2}))),
                    Request::Outputs => None,
                    other => panic!("unexpected request {other:?}"),
                }
            });
            let result = person_workspaces();
            stop_server(&person.olo_socket, worker);
            assert_eq!(requests.into_iter().collect::<Vec<_>>(), [Request::Workspaces, Request::Outputs]);
            assert!(result.unwrap_err().contains("compositor request timed out"));
        });
    }

    fn give_with_destination(dir: &Path, count: u64, mut reply: impl FnMut(&Request) -> Option<Value> + Send + 'static) -> (Outcome, Vec<Request>) {
        let pid = std::process::id();
        let (from, source) = list_windows(dir, "from", move || (1..=count).map(|id| window(id, pid, Some(id as u32 + 40))).collect());
        let screen = fixture_screen(&from);
        let person = Place::person().unwrap();
        let (record, requests) = std::sync::mpsc::channel();
        let target = serve_requests(&person.olo_socket, move |_, line| {
            let request = serde_json::from_str(line).unwrap();
            if request == Request::Workspaces {
                return Some(format!("{}\n", json!({"type":"workspaces","count":2,"current":0})));
            }
            let answer = reply(&request);
            record.send(request).unwrap();
            answer.map(|answer| format!("{answer}\n"))
        });
        let kit_path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
        let kit = serve(&kit_path, move |_| format!("{}\n", json!({"ok": true, "pid": pid})));
        let report = give(&screen, Some((1..=count).collect()), Some(1), None).unwrap();
        stop_server(&from.olo_socket, source);
        stop_server(&kit_path, kit);
        stop_server(&person.olo_socket, target);
        (report, requests.into_iter().collect())
    }

    #[test]
    fn give_deadline_bounds_a_silent_source() {
        isolated_move("moving::tests::give_deadline_bounds_a_silent_source", |dir| {
            let from = Place { screen: Some("from".into()), wayland_display: "from".into(), olo_socket: dir.join("from"), env: MoveTo::default() };
            let listener = UnixListener::bind(&from.olo_socket).unwrap();
            let source = thread::spawn(move || {
                let (mut peer, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&peer).read_line(&mut line).unwrap();
                assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::ListWindows);
                peer.set_read_timeout(Some(Duration::from_secs(18))).unwrap();
                peer.read(&mut [0]).ok() == Some(0)
            });

            let result = give(&fixture_screen(&from), None, None, None);
            assert!(source.join().unwrap(), "Give All left ListWindows connected to the silent source");
            assert!(result.unwrap_err().contains("compositor request timed out"));
        });
    }

    #[test]
    fn give_deadline_covers_every_apps_dispatch() {
        isolated_move("moving::tests::give_deadline_covers_every_apps_dispatch", |dir| {
            let pid = std::process::id();
            let from = Place { screen: Some("from".into()), wayland_display: "from".into(), olo_socket: dir.join("from"), env: MoveTo::default() };
            let all = serde_json::from_value::<Vec<WindowInfo>>(json!([window(1, pid, Some(41)), window(2, pid + 1, Some(42))])).unwrap();
            let (to, target) = list_windows(&dir, "to", Vec::new);
            let runtime = crate::screens::xdg_runtime_dir();
            let first = UnixListener::bind(runtime.join(format!("olo-menus-{pid}.sock"))).unwrap();
            let later = UnixListener::bind(runtime.join(format!("olo-menus-{}.sock", pid + 1))).unwrap();
            let kit = thread::spawn(move || {
                let (mut peer, _) = first.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&peer).read_line(&mut line).unwrap();
                assert_eq!(kit_surface(line.trim_end()), None);
                peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                assert_eq!(peer.read(&mut [0]).unwrap(), 0, "the first app kept the move past its budget");
            });

            let report = move_listed_windows(&from, &all, &[1, 2], &to, Instant::now() + Duration::from_millis(500)).unwrap();
            kit.join().unwrap();
            stop_server(&to.olo_socket, target);
            later.set_nonblocking(true).unwrap();
            assert_eq!(later.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "the second app received a request after the shared deadline");
            assert!(report.went.is_empty());
            assert_eq!(report.stayed.iter().map(|w| (w.window, w.code)).collect::<Vec<_>>(), [(1, Some("no_answer")), (2, Some("no_answer"))]);
        });
    }

    #[test]
    fn give_deadline_caps_a_trickling_proxy_reply_during_stop() {
        isolated_move("moving::tests::give_deadline_caps_a_trickling_proxy_reply_during_stop", |dir| {
            let proxy = crate::screens::xdg_runtime_dir().join(format!("olo-wlproxy-{}.sock", std::process::id()));
            let listener = UnixListener::bind(proxy).unwrap();
            let worker = thread::spawn(move || {
                let (mut peer, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&peer).read_line(&mut line).unwrap();
                assert!(line.starts_with("home "));
                let until = Instant::now() + Duration::from_millis(4500);
                while Instant::now() < until && peer.write_all(b"o").is_ok() {
                    thread::sleep(Duration::from_millis(250));
                }
            });
            let from = Place { screen: Some("from".into()), wayland_display: "from".into(), olo_socket: dir.join("from"), env: MoveTo::default() };
            let started = Instant::now();
            send_home(&fixture_screen(&from));
            let elapsed = started.elapsed();
            worker.join().unwrap();
            assert!(elapsed < Duration::from_millis(3800), "the proxy kept stop waiting for {elapsed:?}");
        });
    }

    #[test]
    fn give_deadline_caps_a_silent_kit_reply_during_stop() {
        isolated_move("moving::tests::give_deadline_caps_a_silent_kit_reply_during_stop", |dir| {
            let mut app = std::process::Command::new("/usr/bin/sleep").arg("25").env(moving::HOME, serde_json::to_string(&MoveTo::default()).unwrap()).spawn().unwrap();
            let pid = app.id();
            let (from, source) = list_windows(&dir, "from", move || vec![window(1, pid, Some(41))]);
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let listener = UnixListener::bind(path).unwrap();
            let worker = thread::spawn(move || {
                let (mut peer, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&peer).read_line(&mut line).unwrap();
                assert_eq!(kit_surface(line.trim_end()), None);
                peer.set_read_timeout(Some(Duration::from_secs(7))).unwrap();
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            });
            let started = Instant::now();
            send_home(&fixture_screen(&from));
            let elapsed = started.elapsed();
            app.kill().unwrap();
            app.wait().unwrap();
            worker.join().unwrap();
            stop_server(&from.olo_socket, source);
            assert!(elapsed < Duration::from_millis(3800), "the Kit move kept stop waiting for {elapsed:?}");
        });
    }

    #[test]
    fn history_followup_send_home_reserves_time_for_kit_after_silent_proxies() {
        isolated_move(concat!(module_path!(), "::history_followup_send_home_reserves_time_for_kit_after_silent_proxies"), |dir| {
            let mut app = std::process::Command::new("/usr/bin/sleep").arg("25").env(moving::HOME, serde_json::to_string(&MoveTo::default()).unwrap()).spawn().unwrap();
            let pid = app.id();
            let runtime = crate::screens::xdg_runtime_dir();
            let _silent: Vec<_> = [std::process::id(), pid].into_iter().map(|id| UnixListener::bind(runtime.join(format!("olo-wlproxy-{id}.sock"))).unwrap()).collect();
            let moved = Arc::new(AtomicBool::new(false));
            let listed = Arc::new(AtomicBool::new(false));
            let (observed_move, observed_list) = (moved.clone(), listed.clone());
            let (from, compositor) = list_windows(&dir, "stop-source", move || {
                observed_list.store(true, Ordering::Release);
                if observed_move.load(Ordering::Acquire) { Vec::new() } else { vec![window(1, pid, None)] }
            });
            let kit_path = runtime.join(format!("olo-menus-{pid}.sock"));
            let received = moved.clone();
            let kit = serve(&kit_path, move |line| {
                let request: Value = serde_json::from_str(line).unwrap();
                assert_eq!(request.get("move"), Some(&serde_json::to_value(MoveTo::default()).unwrap()));
                received.store(true, Ordering::Release);
                format!("{}\n", json!({"ok": true, "pid": pid}))
            });
            let started = Instant::now();
            send_home(&fixture_screen(&from));
            let elapsed = started.elapsed();
            stop_server(&from.olo_socket, compositor);
            stop_server(&kit_path, kit);
            app.kill().unwrap();
            app.wait().unwrap();
            assert_eq!((listed.load(Ordering::Acquire), moved.load(Ordering::Acquire)), (true, true));
            assert!(elapsed < Duration::from_millis(3800), "send_home took {elapsed:?}");
        });
    }

    #[test]
    fn give_rejects_the_replacement_of_the_session_selected_in_the_pane() {
        isolated_move("moving::tests::give_rejects_the_replacement_of_the_session_selected_in_the_pane", |dir| {
            use crate::{LocalScreenSource, ScreenSource};

            let (record, requests) = std::sync::mpsc::channel();
            let runtime = crate::screens::dir();
            let (from, server) = list_windows(&dir, "from", move || {
                record.send(crate::screens::try_lock_lifecycle_in(&runtime, "test").is_ok()).unwrap();
                Vec::new()
            });
            let mut replacement = std::process::Command::new("/usr/bin/sleep").arg0("olo-session").arg("25").env("OLO_SCREEN", "test").spawn().unwrap();
            let mut screen = fixture_screen(&from);
            screen.started = 1000;
            screen.pid = replacement.id() as i32;
            screen.launch_token = Some([1; 16]);
            let source = LocalScreenSource::from_running(&screen, None, None);
            let selected = source.launch_identity();
            assert_eq!(selected, Some(screen.launch_identity()));

            screen.launch_token = Some([2; 16]);
            let folder = crate::screens::dir();
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("test.json"), serde_json::to_vec(&screen).unwrap()).unwrap();
            source.set_launch_identity(Some(screen.launch_identity()));
            assert_eq!(crate::screens::get(&screen.name).unwrap().launch_identity(), screen.launch_identity());

            assert!(source.give_windows(None, None).unwrap_err().contains("could not be verified"));
            let why = source.give_windows(selected, None).unwrap_err();
            assert!(requests.try_recv().is_err(), "the replacement compositor was contacted");
            let selected = source.launch_identity();
            let replacing = crate::screens::try_lock_lifecycle_in(&folder, "test").unwrap();
            assert!(source.give_windows(selected, None).is_err());
            drop(replacing);
            assert!(source.give_windows(selected, None).unwrap_err().contains("no windows"));
            let _released = crate::screens::try_lock_lifecycle_in(&folder, "test").unwrap();
            replacement.kill().unwrap();
            replacement.wait().unwrap();
            stop_server(&from.olo_socket, server);
            assert_eq!(requests.into_iter().collect::<Vec<_>>(), [false], "the session could be replaced during Give");
            assert!(why.contains("was replaced"), "{why}");
        });
    }

    #[test]
    fn give_places_a_reused_id_only_if_its_old_owner_was_known_and_different() {
        isolated_move("moving::tests::give_places_a_reused_id_only_if_its_old_owner_was_known_and_different", |dir| {
            let pid = std::process::id();
            let mut first_list = true;
            let unknown = move || {
                let mut w = window(3, pid, None);
                w["pid"] = Value::Null;
                w
            };
            let (report, requests) = give_with_destination(&dir, 1, move |request| {
                Some(match request {
                    Request::ListWindows if std::mem::take(&mut first_list) => {
                        json!({"type": "windows", "windows": [window(1, pid + 1, Some(40)), window(2, pid, Some(42)), unknown()]})
                    }
                    Request::ListWindows => {
                        let mut unowned = unknown();
                        unowned["id"] = json!(4);
                        json!({"type": "windows", "windows": [window(1, pid, Some(41)), window(2, pid, Some(42)), window(3, pid, Some(43)), unowned, window(5, pid, Some(45))]})
                    }
                    Request::MoveToWorkspace { .. } => json!({"type": "ok"}),
                    other => panic!("unexpected request {other:?}"),
                })
            });
            assert_eq!(report.went[0].windows, [1, 5]);
            assert!(report.went[0].not_placed.is_empty());
            assert_eq!(requests.iter().filter_map(|r| if let Request::MoveToWorkspace { id, .. } = r { Some(*id) } else { None }).collect::<Vec<_>>(), [1, 5]);
        });
    }

    #[test]
    fn an_arrival_with_an_unknown_owner_is_reported_without_placing_it() {
        isolated_move("moving::tests::an_arrival_with_an_unknown_owner_is_reported_without_placing_it", |dir| {
            let pid = std::process::id();
            let mut lists = 0;
            let (report, requests) = give_with_destination(&dir, 1, move |request| {
                assert_eq!(*request, Request::ListWindows);
                lists += 1;
                let windows = match lists {
                    1 => Vec::new(),
                    2 => vec![window(101, pid, Some(41))],
                    _ => {
                        let mut unknown = window(101, pid, Some(41));
                        unknown["pid"] = Value::Null;
                        vec![unknown]
                    }
                };
                Some(json!({"type": "windows", "windows": windows}))
            });
            assert_eq!(requests, [Request::ListWindows, Request::ListWindows, Request::ListWindows]);
            let failure = &report.went[0].not_placed[0];
            assert_eq!((failure.window, failure.confirmed_absent, failure.why.as_str()), (101, false, "window owner could not be verified"));
            let alert = crate::pane::give_result_alert(Some("Workspace 2"), Ok(report)).unwrap();
            assert!(alert.ends_with("\n\nAgent Screens couldn’t tell which app that window belongs to."));
        });
    }

    #[test]
    fn an_unknown_owner_on_recheck_keeps_the_workspace_refusal_visible() {
        isolated_move("moving::tests::an_unknown_owner_on_recheck_keeps_the_workspace_refusal_visible", |dir| {
            let pid = std::process::id();
            let mut lists = 0;
            let (report, requests) = give_with_destination(&dir, 1, move |request| {
                let reply = match request {
                    Request::ListWindows => {
                        lists += 1;
                        let mut arrival = window(101, pid, Some(41));
                        if lists > 3 {
                            arrival["pid"] = Value::Null;
                        }
                        let windows = if lists == 1 { Vec::new() } else { vec![arrival] };
                        json!({"type": "windows", "windows": windows})
                    }
                    Request::MoveToWorkspace { id: 101, .. } => json!({"type": "error", "message": "the monitor was removed"}),
                    other => panic!("unexpected request {other:?}"),
                };
                Some(reply)
            });
            assert!(matches!(requests.as_slice(), [Request::ListWindows, Request::ListWindows, Request::ListWindows, Request::MoveToWorkspace { id: 101, .. }, Request::ListWindows]));
            let failure = &report.went[0].not_placed[0];
            assert_eq!((failure.window, failure.confirmed_absent, failure.why.as_str()), (101, false, "the monitor was removed"));
            let alert = crate::pane::give_result_alert(Some("Workspace 2"), Ok(report)).unwrap();
            assert!(alert.ends_with("\n\nthe monitor was removed"));
        });
    }

    #[test]
    fn a_lost_placement_connection_preserves_confirmed_absence() {
        isolated_move("moving::tests::a_lost_placement_connection_preserves_confirmed_absence", |dir| {
            let pid = std::process::id();
            let mut lists = 0;
            let (report, requests) = give_with_destination(&dir, 2, move |request| match request {
                Request::ListWindows => {
                    lists += 1;
                    let windows = match lists {
                        1 => Vec::new(),
                        2 => vec![window(101, pid, Some(41)), window(102, pid, Some(42))],
                        _ => vec![window(101, pid, Some(41))],
                    };
                    Some(json!({"type": "windows", "windows": windows}))
                }
                Request::MoveToWorkspace { id: 101, .. } => None,
                other => panic!("unexpected request {other:?}"),
            });
            assert!(matches!(requests.as_slice(), [Request::ListWindows, Request::ListWindows, Request::ListWindows, Request::MoveToWorkspace { id: 101, .. }]));
            let failures = &report.went[0].not_placed;
            assert_eq!((failures[0].window, failures[0].confirmed_absent), (101, false));
            assert_eq!((failures[1].window, failures[1].confirmed_absent), (102, true));
            let wire = serde_json::to_value(&report.went[0]).unwrap();
            assert_eq!(
                wire["not_placed"],
                json!([
                    {"window": 101, "why": "compositor closed connection without replying"},
                    {"window": 102, "why": "window is no longer on the desktop"}
                ])
            );
            let alert = crate::pane::give_result_alert(Some("Workspace 2"), Ok(report)).unwrap();
            let heading = tr!("The windows didn’t reach {}. They are on your desktop.", "Workspace 2");
            let reason = tr!("{} isn’t answering.", tr!("Window Server"));
            assert_eq!(alert, format!("{heading}\n\n{reason}"));
        });
    }

    #[test]
    fn destination_snapshot_failure_stops_before_sending_moves() {
        isolated_move("moving::tests::destination_snapshot_failure_stops_before_sending_moves", |dir| {
            let pid = std::process::id();
            let (from, source) = list_windows(&dir, "from", move || vec![window(1, pid, Some(41))]);
            let to = Place { screen: Some("to".into()), wayland_display: "to".into(), olo_socket: dir.join("to"), env: MoveTo::default() };
            let mut first = true;
            let target = serve(&to.olo_socket, move |line| {
                assert_eq!(serde_json::from_str::<Request>(line).unwrap(), Request::ListWindows);
                let reply = if std::mem::replace(&mut first, false) {
                    json!({"type": "error", "message": "destination view unavailable"})
                } else {
                    json!({"type": "windows", "windows": [window(100, pid, Some(49)), window(101, pid, Some(41))]})
                };
                format!("{reply}\n")
            });
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let (record, calls) = std::sync::mpsc::channel();
            let kit = serve(&path, move |line| {
                record.send(kit_surface(line)).unwrap();
                format!("{}\n", json!({"ok": true, "pid": pid}))
            });

            let result = move_windows(&from, &[1], &to);
            stop_server(&from.olo_socket, source);
            stop_server(&to.olo_socket, target);
            stop_server(&path, kit);
            assert_eq!(calls.into_iter().collect::<Vec<_>>(), [], "a failed preflight sent a move and returned {result:?}");
            assert!(result.unwrap_err().contains("destination view unavailable"));
        });
    }

    #[test]
    fn silent_destination_poll_keeps_the_last_arrival() {
        isolated_move("moving::tests::silent_destination_poll_keeps_the_last_arrival", |dir| {
            use std::io::Read as _;

            let pid = std::process::id();
            let (from, source) = list_windows(&dir, "from", move || vec![window(1, pid, Some(41)), window(2, pid, Some(42))]);
            let to = Place { screen: Some("to".into()), wayland_display: "to".into(), olo_socket: dir.join("to"), env: MoveTo::default() };
            let listener = UnixListener::bind(&to.olo_socket).unwrap();
            let target = thread::spawn(move || {
                let request = || {
                    let (peer, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&peer).read_line(&mut line).unwrap();
                    assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::ListWindows);
                    peer
                };
                writeln!(request(), "{}", json!({"type": "windows", "windows": [window(100, pid, Some(49))]})).unwrap();
                writeln!(request(), "{}", json!({"type": "windows", "windows": [window(100, pid, Some(49)), window(101, pid, Some(41))]})).unwrap();
                let mut pending = request();
                pending.set_read_timeout(Some(ARRIVE + Duration::from_secs(10))).unwrap();
                pending.read(&mut [0; 1]).is_ok_and(|n| n == 0)
            });
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let kit = serve(&path, move |_| format!("{}\n", json!({"ok": true, "pid": pid})));

            let report = move_windows(&from, &[1, 2], &to).unwrap();
            stop_server(&from.olo_socket, source);
            stop_server(&path, kit);
            let closed = target.join().unwrap();
            assert_eq!((closed, report.went[0].windows.as_slice()), (true, &[101][..]), "the caller must close the silent socket and retain the last observed arrival");
            assert_eq!(report.stayed.iter().map(|s| s.code).collect::<Vec<_>>(), [Some("not_arrived")], "the other window never arrived");
        });
    }

    #[test]
    fn workspace_placement_rejects_a_reused_destination_id() {
        isolated_move("moving::tests::workspace_placement_rejects_a_reused_destination_id", |dir| {
            let pid = std::process::id();
            let (from, source) = list_windows(&dir, "from", move || vec![window(1, pid, Some(41))]);
            let screen = fixture_screen(&from);
            let person = Place::person().unwrap();
            let socket = person.olo_socket.clone();
            let listener = UnixListener::bind(&socket).unwrap();
            let (record, requests) = std::sync::mpsc::channel();
            let target = thread::spawn(move || {
                let request = |expected| {
                    let (peer, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&peer).read_line(&mut line).unwrap();
                    assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), expected);
                    peer
                };
                writeln!(request(Request::Workspaces), "{}", json!({"type":"workspaces","count":2,"current":0})).unwrap();
                writeln!(request(Request::ListWindows), "{}", json!({"type": "windows", "windows": []})).unwrap();
                // The old compositor can still confirm the arrival on its
                // open connection. Placement will reach the new compositor.
                let mut arrival = request(Request::ListWindows);
                std::fs::remove_file(&socket).unwrap();
                let replacement = serve(&socket, move |line| {
                    let req = serde_json::from_str::<Request>(line).unwrap();
                    let reply = match req {
                        Request::ListWindows => json!({"type": "windows", "windows": [window(101, pid + 1, Some(49))]}),
                        Request::MoveToWorkspace { .. } => json!({"type": "ok"}),
                        _ => panic!("unexpected replacement request {req:?}"),
                    };
                    record.send(req).unwrap();
                    format!("{reply}\n")
                });
                writeln!(arrival, "{}", json!({"type": "windows", "windows": [window(101, pid, Some(41))]})).unwrap();
                replacement
            });
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let kit = serve(&path, move |_| format!("{}\n", json!({"ok": true, "pid": pid})));

            let report = give(&screen, Some(vec![1]), Some(1), None).unwrap();
            stop_server(&from.olo_socket, source);
            stop_server(&path, kit);
            stop_server(&person.olo_socket, target.join().unwrap());
            assert!(report.stayed.is_empty());
            assert_eq!(report.went[0].windows, [101]);
            let requests: Vec<_> = requests.into_iter().collect();
            assert_eq!(requests, [Request::ListWindows], "the replacement compositor must never place the reused window 101");
            assert_eq!(report.went[0].not_placed[0].window, 101);
            assert!(report.went[0].not_placed[0].confirmed_absent);
            assert!(crate::pane::give_result_alert(Some("Workspace 2"), Ok(report)).is_none());
        });
    }

    #[test]
    fn a_local_screen_timeout_names_the_compositor() {
        let dir = crate::test_dir::with_limit("mv-timeout-", 107 - "/silent".len());
        let socket = dir.path().join("silent");
        let listener = UnixListener::bind(&socket).unwrap();
        crate::test_wait::silent(listener, Request::ListWindows, move || {
            let why = crate::screens::request_unix_deadline(&socket, &Request::ListWindows, Duration::from_millis(200)).unwrap_err();
            assert!(why.contains("compositor") && why.contains("timed out") && !why.contains("Rex"), "{why}");
        });
    }

    #[test]
    fn a_refused_move_does_not_poll_the_destination_for_arrivals() {
        isolated_move("moving::tests::a_refused_move_does_not_poll_the_destination_for_arrivals", |dir| {
            let pid = std::process::id();
            let (from, source) = list_windows(&dir, "from", move || {
                let mut direct = window(2, pid + 1, Some(42));
                direct["kept"] = json!(false);
                vec![window(1, pid, Some(41)), direct]
            });
            let (record, calls) = std::sync::mpsc::channel();
            let (to, target) = list_windows(&dir, "to", move || {
                record.send(()).unwrap();
                vec![]
            });
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let kit = serve(&path, |_| "{\"ok\":false,\"error\":\"the app refused\"}\n".into());

            let direct_only = move_windows(&from, &[2], &to).unwrap();
            let refused = move_windows(&from, &[1], &to).unwrap();
            stop_server(&from.olo_socket, source);
            stop_server(&to.olo_socket, target);
            stop_server(&path, kit);
            assert!(direct_only.went.is_empty() && refused.went.is_empty());
            assert_eq!(direct_only.stayed[0].code, Some("not_through_olo"));
            assert_eq!(refused.stayed[0].why, "the app refused");
            assert_eq!(calls.into_iter().count(), 1, "only the attempted move needs a destination snapshot");
        });
    }

    #[test]
    fn workspace_errors_keep_the_move_report_and_later_placements() {
        isolated_move("moving::tests::workspace_errors_keep_the_move_report_and_later_placements", |dir| {
            let pid = std::process::id();
            let (from, source) = list_windows(&dir, "from", move || {
                let mut direct = window(4, pid + 1, Some(44));
                direct["kept"] = json!(false);
                vec![window(1, pid, Some(41)), window(2, pid, Some(42)), window(3, pid, Some(43)), direct]
            });
            let screen = fixture_screen(&from);
            let person = Place::person().unwrap();
            let mut lists = 0;
            let mut placement_socket = None;
            let mut closed = false;
            let (record, placed) = std::sync::mpsc::channel();
            let target = serve_requests(&person.olo_socket, move |connection, line| {
                let reply = match serde_json::from_str::<Request>(line).unwrap() {
                    Request::Workspaces => json!({"type":"workspaces","count":2,"current":0,"displays":[{"output":"output","current":1}]}),
                    Request::ListWindows => {
                        lists += 1;
                        if lists == 3 {
                            placement_socket = Some(connection);
                        }
                        let mut windows = vec![window(100, pid, Some(49))];
                        if lists > 1 {
                            windows.extend((if closed { 102 } else { 101 }..=103).map(|id| window(id, pid, Some(id as u32 - 60))));
                        }
                        json!({"type": "windows", "windows": windows})
                    }
                    Request::MoveToWorkspace { id, index, output } => {
                        assert_eq!(placement_socket, Some(connection), "the placement used a fresh, unvalidated connection");
                        record.send((id, index, output)).unwrap();
                        match id {
                            101 => {
                                closed = true;
                                json!({"type": "error", "message": "workspace unavailable"})
                            }
                            102 => json!({"type": "ok"}),
                            103 => json!({"type": "error", "message": "display no longer connected"}),
                            _ => panic!("workspace request for an unrelated window {id}"),
                        }
                    }
                    other => panic!("unexpected request {other:?}"),
                };
                Some(format!("{reply}\n"))
            });
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let kit = serve(&path, move |_| format!("{}\n", json!({"ok": true, "pid": pid})));

            let result = give(&screen, Some(vec![1, 2, 3, 4]), None, Some("output".into()));
            stop_server(&from.olo_socket, source);
            stop_server(&person.olo_socket, target);
            stop_server(&path, kit);
            let report = result.expect("workspace failures must preserve the move report");
            assert_eq!(report.went[0].windows, [101, 102, 103]);
            assert_eq!(report.stayed.iter().map(|s| s.window).collect::<Vec<_>>(), [4]);
            let failures = &report.went[0].not_placed;
            assert!(failures[0].confirmed_absent && !failures[1].confirmed_absent);
            let wire = serde_json::to_value(&report.went[0]).unwrap();
            assert!(wire.get("note").is_none());
            assert_eq!(wire["not_placed"], json!([{"window": 101, "why": "workspace unavailable"}, {"window": 103, "why": "display no longer connected"}]));
            assert_eq!(placed.into_iter().collect::<Vec<_>>(), [101, 102, 103].map(|id| (id, 1, Some("output".into()))));
            let refusal = report.stayed[0].why.clone();
            let alert = crate::pane::give_result_alert(Some("D1 Workspace 2"), Ok(report)).unwrap();
            let heading = "Some windows stayed on the agent screen. Some windows didn’t reach D1 Workspace 2. They are on your desktop.";
            assert_eq!(alert, format!("{heading}\n\n{refusal}\n\ndisplay no longer connected"));
            assert!(!alert.contains("workspace unavailable"), "a confirmed closed window belongs only in the agent receipt");
        });
    }

    #[test]
    fn a_silent_workspace_confirmation_reports_every_arrival_without_reconnecting() {
        isolated_move("moving::tests::a_silent_workspace_confirmation_reports_every_arrival_without_reconnecting", |dir| {
            let pid = std::process::id();
            let (from, source) = list_windows(&dir, "from", move || vec![window(1, pid, Some(41)), window(2, pid, Some(42))]);
            let screen = fixture_screen(&from);
            let person = Place::person().unwrap();
            let mut lists = 0;
            let target = serve(&person.olo_socket, move |line| {
                let request = serde_json::from_str::<Request>(line).unwrap();
                if request == Request::Workspaces {
                    return format!("{}\n", json!({"type":"workspaces","count":2,"current":0}));
                }
                assert_eq!(request, Request::ListWindows);
                lists += 1;
                match lists {
                    1 => "{\"type\":\"windows\",\"windows\":[]}\n".into(),
                    2 => format!("{}\n", json!({"type": "windows", "windows": [window(101, pid, Some(41)), window(102, pid, Some(42))]})),
                    3 => String::new(),
                    _ => panic!("placement opened another connection after its deadline"),
                }
            });
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let kit = serve(&path, move |_| format!("{}\n", json!({"ok": true, "pid": pid})));

            let report = give(&screen, Some(vec![1, 2]), Some(1), None).unwrap();
            stop_server(&from.olo_socket, source);
            stop_server(&path, kit);
            stop_server(&person.olo_socket, target);
            assert_eq!(report.went[0].windows, [101, 102]);
            assert!(report.stayed.is_empty());
            let failures = &report.went[0].not_placed;
            assert_eq!(failures.iter().map(|failure| (failure.window, failure.confirmed_absent)).collect::<Vec<_>>(), [(101, false), (102, false)]);
            assert!(failures.iter().all(|failure| failure.why == "compositor request timed out"));
            assert_eq!(crate::pane::give_result_alert(Some("Workspace 2"), Ok(report)).unwrap(), "The windows didn’t reach Workspace 2. They are on your desktop.\n\nWindow Server isn’t answering.");
        });
    }

    #[test]
    fn a_missing_selected_surface_never_asks_kit_to_move_the_whole_app() {
        isolated_move("moving::tests::a_missing_selected_surface_never_asks_kit_to_move_the_whole_app", |dir| {
            use std::sync::atomic::AtomicU32;

            let pid = std::process::id();
            let copy = pid + 1;
            let runtime = crate::screens::xdg_runtime_dir();
            let kit_path = runtime.join(format!("olo-menus-{pid}.sock"));
            let proxy_path = runtime.join(format!("olo-wlproxy-{pid}.sock"));
            let mut results = Vec::new();
            for proxy_owns_window in [false, true] {
                let name = if proxy_owns_window { "proxy" } else { "kit" };
                let (from, source) = list_windows(&dir, &format!("missing-from-{name}"), move || vec![window(1, pid, None), window(2, pid, Some(42)), window(3, pid, Some(43))]);
                let arrived = Arc::new(AtomicU32::new(0));
                let sees_move = arrived.clone();
                let (to, target) = list_windows(&dir, &format!("missing-to-{name}"), move || match sees_move.load(Ordering::Relaxed) {
                    0 => vec![],
                    1 => vec![window(102, if proxy_owns_window { pid } else { copy }, Some(42))],
                    _ => (101..=103).map(|id| window(id, pid, Some(id as u32 - 60))).collect(),
                });
                let (record, calls) = std::sync::mpsc::channel();
                let accepts_kit = arrived.clone();
                let kit = serve(&kit_path, move |line| {
                    let surface = kit_surface(line);
                    record.send(surface).unwrap();
                    let reply = if proxy_owns_window {
                        json!({"ok": false, "error": moving::NOT_KIT})
                    } else if surface == Some(42) {
                        accepts_kit.store(1, Ordering::Relaxed);
                        json!({"ok": true, "pid": copy})
                    } else {
                        accepts_kit.store(3, Ordering::Relaxed);
                        json!({"ok": true, "pid": pid})
                    };
                    format!("{reply}\n")
                });
                let proxy = proxy_owns_window.then(|| {
                    serve(&proxy_path, move |line| match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                        ["list"] => format!("{pid} -\n\n"),
                        ["version"] => "ok 2\n".into(),
                        ["move", who, _, "42", _] if who.parse() == Ok(pid) => {
                            arrived.store(1, Ordering::Relaxed);
                            "ok\n".into()
                        }
                        _ => panic!("unexpected proxy request {line}"),
                    })
                });

                let outcome = move_windows(&from, &[1, 2], &to).unwrap();
                stop_server(&from.olo_socket, source);
                stop_server(&to.olo_socket, target);
                stop_server(&kit_path, kit);
                std::fs::remove_file(&kit_path).unwrap();
                if let Some(proxy) = proxy {
                    stop_server(&proxy_path, proxy);
                }
                let went: Vec<_> = outcome.went.into_iter().map(|w| (w.now, w.how, w.windows)).collect();
                let stayed: Vec<_> = outcome.stayed.into_iter().map(|w| (w.window, w.code)).collect();
                results.push((calls.into_iter().collect::<Vec<_>>(), went, stayed));
            }
            let expected = |now, how| (vec![Some(42)], vec![(now, how, vec![102])], vec![(1, Some("one_window"))]);
            assert_eq!(results, [expected(copy, "copy"), expected(pid, "proxy")]);
        });
    }

    #[test]
    fn a_kit_refusal_that_starts_like_a_timeout_keeps_its_reason_and_the_next_move() {
        isolated_move("moving::tests::a_kit_refusal_that_starts_like_a_timeout_keeps_its_reason_and_the_next_move", |dir| {
            let reason = "it didn't answer the save request";
            let pid = std::process::id();
            let copy = pid + 1;
            let (from, source) = list_windows(&dir, "refused-from", move || (1..=3).map(|id| window(id, pid, Some(id as u32 + 40))).collect());
            let arrived = Arc::new(AtomicBool::new(false));
            let sees_copy = arrived.clone();
            let (to, target) = list_windows(&dir, "refused-to", move || if sees_copy.load(Ordering::Relaxed) { vec![window(102, copy, Some(42))] } else { vec![] });
            let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
            let (record, calls) = std::sync::mpsc::channel();
            let kit = serve(&path, move |line| {
                let surface = kit_surface(line);
                record.send(surface).unwrap();
                let reply = match surface {
                    Some(41) => json!({"ok": false, "error": reason}),
                    Some(42) => {
                        arrived.store(true, Ordering::Relaxed);
                        json!({"ok": true, "pid": copy})
                    }
                    _ => panic!("unexpected kit request {line}"),
                };
                format!("{reply}\n")
            });

            let outcome = move_windows(&from, &[1, 2], &to).unwrap();
            stop_server(&from.olo_socket, source);
            stop_server(&to.olo_socket, target);
            stop_server(&path, kit);
            let went: Vec<_> = outcome.went.into_iter().map(|w| (w.now, w.how, w.windows)).collect();
            let stayed: Vec<_> = outcome.stayed.iter().map(|w| (w.window, w.code, w.why.as_str())).collect();
            assert_eq!((went, stayed, calls.into_iter().collect::<Vec<_>>()), (vec![(copy, "copy", vec![102])], vec![(1, None, reason)], vec![Some(41), Some(42)]));
        });
    }

    #[test]
    fn kit_disconnect_reports_each_unanswered_window() {
        isolated_move("moving::tests::kit_disconnect_reports_each_unanswered_window", |dir| {
            let pid = std::process::id();
            let copy = pid + 1;
            let mut results = Vec::new();
            for (index, (copied, closes_after_refusal)) in [(false, false), (true, false), (true, true)].into_iter().enumerate() {
                let (from, source) = list_windows(&dir, &format!("from-{index}"), move || (1..=4).map(|id| window(id, pid, Some(id as u32 + 40))).collect());
                let arrived = Arc::new(AtomicBool::new(false));
                let sees_copy = arrived.clone();
                let (to, target) = list_windows(&dir, &format!("to-{index}"), move || if sees_copy.load(Ordering::Relaxed) { vec![window(101, copy, Some(63))] } else { vec![] });
                let path = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock"));
                let listener = UnixListener::bind(&path).unwrap();
                let socket = path.clone();
                let kit = thread::spawn(move || {
                    let answer = |surface: Value, result: Option<Value>| {
                        let (mut peer, _) = listener.accept().unwrap();
                        let mut line = String::new();
                        BufReader::new(&peer).read_line(&mut line).unwrap();
                        let request: Value = serde_json::from_str(&line).unwrap();
                        assert_eq!(request["move"]["surface"], surface);
                        if !copied && result.is_none() || closes_after_refusal && surface == json!(42) {
                            std::fs::remove_file(&socket).unwrap();
                        }
                        if let Some(result) = result {
                            if result["ok"] == true {
                                arrived.store(true, Ordering::Relaxed);
                            }
                            writeln!(peer, "{result}").unwrap();
                        }
                    };
                    answer(Value::Null, Some(json!({"ok": false, "error": "whole move refused"})));
                    if copied {
                        answer(json!(41), Some(json!({"ok": true, "pid": copy})));
                        answer(json!(42), Some(json!({"ok": false, "error": "keep the second window"})));
                        if !closes_after_refusal {
                            answer(json!(43), None);
                        }
                    } else {
                        answer(json!(41), None);
                    }
                });

                let outcome = move_windows(&from, &[1, 2, 3, 4], &to).unwrap();
                kit.join().unwrap();
                if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
                stop_server(&from.olo_socket, source);
                stop_server(&to.olo_socket, target);
                let went: Vec<_> = outcome.went.into_iter().map(|w| (w.pid, w.now, w.how, w.windows)).collect();
                let stayed: Vec<_> = outcome.stayed.iter().map(|w| (w.window, w.code)).collect();
                let refusal = outcome.stayed.into_iter().find(|w| w.code.is_none()).map(|w| w.why);
                results.push((went, stayed, refusal));
            }
            let after_copy = || (vec![(pid, copy, "copy", vec![101])], vec![(2, None), (3, Some("no_answer")), (4, Some("no_answer"))], Some("keep the second window".into()));
            let unanswered = (1..=4).map(|id| (id, Some("no_answer"))).collect();
            assert_eq!(results, [(vec![], unanswered, None), after_copy(), after_copy()]);
        });
    }

    #[test]
    fn a_partial_proxy_move_reports_each_surface_once() {
        isolated_move("moving::tests::a_partial_proxy_move_reports_each_surface_once", |dir| {
            let pid = std::process::id();
            let mut results = Vec::new();
            for (index, requested) in [vec![1, 2], vec![2, 1, 1], vec![4, 1, 2]].into_iter().enumerate() {
                let (from, source) = list_windows(&dir, &format!("proxy-from-{index}"), move || {
                    let mut refused = window(2, pid, Some(42));
                    refused["app_id"] = json!("olo.chrome");
                    vec![window(1, pid, Some(41)), refused, window(3, pid, Some(43)), window(4, pid, None)]
                });
                let arrived = Arc::new(AtomicBool::new(false));
                let sees_move = arrived.clone();
                let (to, target) = list_windows(&dir, &format!("proxy-to-{index}"), move || {
                    let mut windows = vec![window(100, pid, Some(64))];
                    if sees_move.load(Ordering::Relaxed) {
                        windows.push(window(101, pid, Some(41)));
                    }
                    windows
                });
                let path = crate::screens::xdg_runtime_dir().join(format!("olo-wlproxy-{pid}.sock"));
                let (record, calls) = std::sync::mpsc::channel();
                let proxy = serve(&path, move |line| match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                    ["list"] => format!("{pid} -\n\n"),
                    ["version"] => "ok 2\n".into(),
                    ["move", who, _to, surface, _from] => {
                        assert_eq!(who.parse::<u32>().unwrap(), pid);
                        let surface = surface.parse::<u32>().unwrap();
                        record.send(surface).unwrap();
                        match surface {
                            41 => {
                                arrived.store(true, Ordering::Relaxed);
                                "ok\n".into()
                            }
                            42 => "error: the second surface refused\n".into(),
                            _ => panic!("unexpected surface {surface}"),
                        }
                    }
                    _ => panic!("unexpected proxy request {line}"),
                });

                let outcome = move_windows(&from, &requested, &to).unwrap();
                stop_server(&from.olo_socket, source);
                stop_server(&to.olo_socket, target);
                stop_server(&path, proxy);
                std::fs::remove_file(path).unwrap();
                let went: Vec<_> = outcome.went.into_iter().map(|w| (w.pid, w.now, w.how, w.app_id, w.windows)).collect();
                let stayed: Vec<_> = outcome.stayed.into_iter().map(|w| (w.window, w.code, w.code.is_none().then_some(w.why))).collect();
                results.push((went, stayed, calls.into_iter().collect::<Vec<_>>()));
            }
            let expected = |surfaces, mut stayed: Vec<_>| {
                stayed.push((2, None, Some("the second surface refused".into())));
                (vec![(pid, pid, "proxy", "olo.tracker".into(), vec![101])], stayed, surfaces)
            };
            assert_eq!(results, [expected(vec![41, 42], vec![]), expected(vec![42, 41], vec![]), expected(vec![41, 42], vec![(4, Some("one_window"), None)])]);
        });
    }

    #[test]
    fn movable_leaves_out_what_cannot_move() {
        let w = |id: u64, pid: Option<i32>, kept: bool| -> WindowInfo {
            serde_json::from_value(serde_json::json!({ "id": id, "app_id": "a", "title": "t", "pid": pid, "workspace": 0, "minimized": false, "focused": false, "kept": kept })).unwrap()
        };
        assert_eq!(movable(&[w(1, Some(10), true), w(2, None, true), w(3, Some(11), false)]), vec![1]);
    }

    #[test]
    fn a_move_report_identifies_direct_and_unknown_windows() {
        use serde_json::json;

        crate::test_wait::guarded(|| {
            let folder = crate::test_dir::with_limit("move-", 107 - "/server".len());
            let path = folder.path().join("server");
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let from = Place { screen: None, wayland_display: "local".into(), olo_socket: path, env: MoveTo::default() };
            let to = Place { screen: Some("review".into()), ..from.clone() };
            let server = std::thread::spawn(move || {
                let window = |id, pid: Option<i32>| json!({"id":id,"app_id":"olo.tracker","title":"Project","pid":pid,"workspace":0,"minimized":false,"focused":false,"kept":false});
                let windows = [window(1, Some(10)), window(2, None)];
                loop {
                    let (mut peer, _) = listener.accept().unwrap();
                    let mut request = String::new();
                    if BufReader::new(&peer).read_line(&mut request).unwrap() == 0 {
                        break;
                    }
                    assert_eq!(serde_json::from_str::<Request>(&request).unwrap(), Request::ListWindows);
                    writeln!(peer, "{}", json!({"type":"windows","windows":windows})).unwrap();
                }
            });
            let report = serde_json::to_value(move_windows(&from, &[1, 2], &to).unwrap()).unwrap();
            assert_eq!(report["stayed"][0]["code"], "not_through_olo");
            assert_eq!(report["stayed"][0]["window"], 1);
            assert_eq!(report["stayed"][0]["app_id"], "olo.tracker");
            assert!(report["stayed"][0]["why"].as_str().unwrap().contains("Tracker"));
            assert_eq!(report["stayed"][1]["code"], "unknown_program");
            drop(UnixStream::connect(&from.olo_socket).unwrap());
            server.join().unwrap();
        });
    }

    #[test]
    fn final_pass_b5_send_home_bounded_on_stalled_compositor() {
        isolated_move(concat!(module_path!(), "::final_pass_b5_send_home_bounded_on_stalled_compositor"), |dir| {
            let sock = dir.join("stalled-comp.sock");
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let scr = Screen {
                name: "qa".into(),
                wayland_display: "wayland-stalled".into(),
                olo_socket: sock,
                pid: 0,
                width: 800,
                height: 600,
                scale: 1.0,
                sound: false,
                started: 1000,
                launch_token: None,
                bus: None,
                a11y: None,
            };
            crate::test_wait::silent(listener, Request::ListWindows, move || send_home(&scr));
        });
    }
}

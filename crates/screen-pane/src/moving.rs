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
    collections::{BTreeMap, HashSet},
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use olo_kit::moving::{self, MoveTo};
use olo_kit::{tr, words};
use olo_protocol::{Client, Reply, Request, WindowInfo};

use crate::screens::Screen;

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
        match self.client()?.request(&Request::ListWindows).map_err(|e| e.to_string())? {
            Reply::Windows { windows } => Ok(windows),
            other => Err(format!("unexpected reply {other:?}")),
        }
    }

    /// Query this place's windows within a strict monotonic deadline (never
    /// hanging indefinitely if a screen's compositor stops answering — B.5).
    pub fn windows_within(&self, limit: Duration) -> Result<Vec<WindowInfo>, String> {
        match crate::screens::request_unix_deadline(&self.olo_socket, &Request::ListWindows, limit)? {
            Reply::Windows { windows } => Ok(windows),
            other => Err(format!("unexpected reply {other:?}")),
        }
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
fn tell(proxy: &Path, line: &str) -> Result<Vec<String>, String> {
    let s = UnixStream::connect(proxy).map_err(|e| format!("olo-wlproxy at {}: {e}", proxy.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;
    (&s).write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string())?;
    let list = line == "list";
    let mut out = Vec::new();
    for l in BufReader::new(&s).lines() {
        let l = l.map_err(|e| e.to_string())?;
        if list && l.is_empty() {
            break;
        }
        out.push(l);
        if !list {
            break;
        }
    }
    Ok(out)
}

/// The proxy that has program `pid`'s connection.
fn proxy_of(pid: u32) -> Option<PathBuf> {
    proxies().into_iter().find(|p| tell(p, "list").is_ok_and(|lines| lines.iter().any(|l| l.split(' ').next() == Some(&pid.to_string()))))
}

/// Finds the proxy and its protocol version once. Each call moves the
/// named surface, or all of the program on `from` if no surface is named.
fn proxy_mover(pid: u32, from: &Place, to: &Place, missing: Refusal) -> Result<impl Fn(Option<u32>) -> Result<(), Refusal>, Refusal> {
    let proxy = proxy_of(pid).ok_or(missing)?;
    let (from, to) = (from.proxied().display().to_string(), to.proxied().display().to_string());
    // Older proxies only know how to move the whole program.
    let one_by_one = tell(&proxy, "version")?.first().and_then(|v| v.strip_prefix("ok ")).and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v >= 2);
    Ok(move |surface| {
        let line = match (surface, one_by_one) {
            (None, true) => format!("move {pid} {to} * {from}"),
            (None, false) => format!("move {pid} {to}"),
            (Some(_), false) => return Err(Refusal::OldProxy),
            (Some(surface), true) => format!("move {pid} {to} {surface} {from}"),
        };
        match tell(&proxy, &line)?.first().map(String::as_str) {
            Some("ok") => Ok(()),
            Some(e) => {
                let reason = e.strip_prefix("error: ").unwrap_or(e);
                Err(if reason.trim().is_empty() { Refusal::ProxySilent } else { Refusal::Reported(reason.to_owned()) })
            }
            None => Err(Refusal::ProxySilent),
        }
    })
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
    /// Anything to say of how it went (nothing now: a program's other
    /// windows went with one of them until 2026-12-02).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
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

/// Move the windows `ids` (on `from`) to `to`. An app all of whose
/// windows there are going goes whole; one keeping some sends the others
/// alone: a kit app by a copy of itself, where it can; another program
/// by a connection of the window's own.
pub fn move_windows(from: &Place, ids: &[u64], to: &Place) -> Result<Outcome, String> {
    let all = from.windows()?;
    // (What is on `to` already: a program may have windows there.)
    let before: Vec<u64> = to.windows().unwrap_or_default().iter().map(|w| w.id).collect();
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
    // What each program's windows were before, to know they've come.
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
            let answer = moving::ask(pid, &MoveTo { surface, ..to.env.clone() });
            if answer.ok {
                let now = answer.pid.unwrap_or(pid);
                let how = if now == pid { "kit" } else { "copy" };
                let expect = if now == pid { theirs.len() } else { 1 };
                waiting.push((Went { pid, now, app_id: app_id.clone(), windows: Vec::new(), how, note: None }, expect));
                if now == pid {
                    break;
                }
                continue;
            }
            let silent = answer.error.as_deref() == Some(moving::NO_ANSWER);
            if answer.error.as_deref() == Some(moving::NOT_KIT) || silent {
                if first {
                    let socket = crate::screens::xdg_runtime_dir().join(format!("olo-menus-{pid}.sock")).exists();
                    by_proxy = Some((k, if socket && silent { Refusal::NoAnswer } else { Refusal::NotThroughOlo }));
                } else {
                    // The app already answered us. Keep its previous replies and
                    // report each request left when its command socket stopped answering.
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
            let move_one = |surface| match proxy.get_or_init(|| proxy_mover(pid, from, to, missing.clone())) {
                Ok(send) => send(surface),
                Err(why) => Err(why.clone()),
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
                waiting.push((Went { pid, now: pid, app_id: moved_app.clone(), windows: Vec::new(), how: "proxy", note: None }, moved));
            }
        }
    }
    // Until each has its windows there.
    let until = Instant::now() + ARRIVE;
    loop {
        let there = to.windows().unwrap_or_default();
        let mut done = true;
        for (went, expect) in &mut waiting {
            went.windows = there.iter().filter(|w| w.pid == Some(went.now as i32) && !before.contains(&w.id)).map(|w| w.id).collect();
            done &= went.windows.len() >= *expect;
        }
        if done || Instant::now() > until {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for (went, _) in waiting {
        if went.windows.is_empty() {
            out.stayed.push(Refusal::NotArrived.report(0, &went.app_id, to, &entries));
        }
        out.went.push(went);
    }
    Ok(out)
}

/// Screen `s`'s windows (`ids`; None, all it can give) to the person's
/// display, onto its workspace `index` (from 0) of `output` (the active
/// display when None), or wherever they come (`index` None).
pub fn give(s: &Screen, ids: Option<Vec<u64>>, index: Option<u32>, output: Option<String>) -> Result<Outcome, String> {
    let person = Place::person()?;
    let from = Place::screen(s);
    let ids = match ids.filter(|i| !i.is_empty()) {
        Some(ids) => ids,
        None => movable(&from.windows()?),
    };
    if ids.is_empty() {
        return Err(format!("screen {} has no windows to give", s.name));
    }
    let outcome = move_windows(&from, &ids, &person)?;
    if let Some(index) = index {
        for id in outcome.went.iter().flat_map(|w| &w.windows) {
            person.request(&Request::MoveToWorkspace { id: *id, index, output: output.clone() })?;
        }
    }
    Ok(outcome)
}

/// The person's display-workspaces, as Deskbar names them ("D1 Workspace
/// 2" among several displays), each with its display (connector) and
/// index: where windows can be given.
pub fn person_workspaces() -> Result<Vec<(String, u32, String)>, String> {
    let person = Place::person()?;
    let count = match person.request(&Request::Workspaces)? {
        Reply::Workspaces { count, .. } => count,
        _ => 1,
    };
    let outputs = match person.request(&Request::Outputs)? {
        Reply::Outputs { outputs } => outputs,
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
    let deadline = Instant::now() + Duration::from_secs(3);
    let place = Place::screen(s);
    let from = place.proxied();
    for p in proxies() {
        let _ = tell(&p, &format!("home {}", from.display()));
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return;
    }
    let windows = place.windows_within(rem.min(Duration::from_millis(800))).unwrap_or_default();
    let mut pids: Vec<u32> = windows.iter().filter_map(|w| w.pid).map(|p| p as u32).collect();
    pids.sort_unstable();
    pids.dedup();
    let homes: Vec<(u32, MoveTo)> = pids.into_iter().filter_map(|pid| Some((pid, home_of(pid)?))).collect();
    if homes.is_empty() {
        return;
    }
    for (pid, home) in &homes {
        if Instant::now() >= deadline {
            break;
        }
        let answer = moving::ask(*pid, home);
        if !answer.ok {
            tracing::warn!("pid {pid} didn't go back to the person's display: {}", answer.error.unwrap_or_default());
        }
    }
    // (Gone from the screen, or until the overall deadline.)
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let Ok(left) = place.windows_within(rem.min(Duration::from_millis(500))) else {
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
        os::unix::net::UnixListener,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
    };

    fn isolated_move(name: &str, test: impl FnOnce(PathBuf) + Send + 'static) {
        const CHILD: &str = "OLO_MOVE_TEST_CHILD";
        const SCREEN_DIR: &str = "screens";
        if std::env::var_os(CHILD).is_some() {
            crate::screens::keep_in_test_folders(SCREEN_DIR.into());
            crate::test_wait::guarded(move || test(PathBuf::from(".")));
            return;
        }
        // The sockets use paths relative to the private working directory,
        // so their Unix address length does not depend on TMPDIR.
        let dir = crate::test_dir::new("mv-");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .current_dir(dir.path())
            .env_clear()
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", Path::new(SCREEN_DIR).join("runtime"))
            .env("HOME", dir.path())
            .env("TMPDIR", dir.path())
            .spawn()
            .unwrap();
        let until = Instant::now() + crate::test_wait::HANG_GUARD;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "move fixture failed: {name}");
                return;
            }
            if Instant::now() >= until {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("move fixture hung: {name}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn serve(path: &Path, mut answer: impl FnMut(&str) -> String + Send + 'static) -> JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        thread::spawn(move || {
            loop {
                let (mut peer, _) = listener.accept().unwrap();
                let mut line = String::new();
                if BufReader::new(&peer).read_line(&mut line).unwrap() == 0 {
                    break;
                }
                peer.write_all(answer(line.trim_end()).as_bytes()).unwrap();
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

    fn kit_surface(line: &str) -> Option<u64> {
        let request: Value = serde_json::from_str(line).unwrap();
        request.get("move").unwrap()["surface"].as_u64()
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
        let folder = crate::test_dir::with_limit("olo-moving-b5-", 107 - "/stalled-comp.sock".len());
        let dir = folder.path();
        let sock = dir.join("stalled-comp.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let scr =
            Screen { name: "qa".into(), wayland_display: "wayland-stalled".into(), olo_socket: sock, pid: 0, width: 800, height: 600, scale: 1.0, sound: false, started: 1000, bus: None, a11y: None };
        crate::test_wait::silent(listener, Request::ListWindows, move || send_home(&scr));
    }
}

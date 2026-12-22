//! The proxy's control socket, `$XDG_RUNTIME_DIR/olo-wlproxy-PID.sock`:
//! moving programs between app_servers (`olo-screen take` and `give`).
//! A line a request, answered with a line (`list`: a line a program, then
//! an empty one), then the connection closes:
//!
//! - `list` → `PID UPSTREAM` for each program, UPSTREAM the socket of the
//!   app_server it is on (`-` for the proxy's own); and `PID UPSTREAM
//!   window` for each window of it on an app_server by a connection of
//!   its own (`client::split`).
//! - `version` → `ok 4`: this proxy moves one window and routes new launches. One from
//!   before answers `error: unknown request`.
//! - `where PID` → `ok PATH`: the app_server program PID's own
//!   connection is on, by its socket for proxied programs: where a
//!   window it opens now opens (Deskbar asks, for a program with windows
//!   on an agent screen).
//! - `launch PID TOKEN PATH` → `ok`: remember the compositor that issued
//!   TOKEN to a launcher, for the named program's new Wayland toplevel.
//! - `move PID PATH` → `ok`, or `error: WHY`: program PID, all of it, to
//!   the app_server listening for proxied programs at PATH (another
//!   session's `olo-wayland-N-proxied`; the proxy's own, or `-`, brings
//!   it back).
//! - `move PID PATH SURFACE FROM` → the same for one window: the one
//!   whose `wl_surface` the app_server at FROM (`-`: the proxy's own)
//!   knows by the id SURFACE (`WindowInfo::surface`). The program's other
//!   windows stay where they are. SURFACE `*`: all of the program that
//!   is on the app_server at FROM, and nothing of it that is elsewhere.
//! - `home PATH` → `ok N`: every program, and every window, on the
//!   app_server at PATH back to the proxy's own (a screen about to
//!   stop).
//!
//! Version 4 adds move-v4 and home-v4. Their tagged paths are hexadecimal
//! bytes, with '-' reserved for the proxy's own display in move-v4.
//! where-v4 returns the tagged path. launch-v4 takes one as its destination.
//!
//! Reads, destination checks and replies advance alongside Wayland traffic.

mod peers;

use std::{
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
};

use olo_protocol::wlproxy::{BYTE_PATH_VERSION, decode_path, encode_path};

use crate::client::Client;
pub use peers::Control;

const VERSION: u32 = BYTE_PATH_VERSION;

/// Where proxy `pid` listens for control.
pub fn path_for(pid: u32) -> PathBuf {
    olo_xdg::runtime_dir().join(format!("olo-wlproxy-{pid}.sock"))
}

pub fn listen() -> Option<Control> {
    let path = path_for(std::process::id());
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            crate::log(format!("no control socket ({e}): programs can't be moved to other screens"));
            return None;
        }
    };
    listener.set_nonblocking(true).ok()?;
    Some(Control::new(listener, path))
}

pub fn remove(control: &Option<Control>) {
    if let Some(c) = control {
        let _ = std::fs::remove_file(c.path());
    }
}

fn same(a: &Path, b: &Path) -> bool {
    a == b || std::fs::canonicalize(a).ok().zip(std::fs::canonicalize(b).ok()).is_some_and(|(a, b)| a == b)
}

fn place(path: PathBuf, home: &Path) -> Option<PathBuf> {
    (!same(&path, home)).then_some(path)
}

fn same_place(a: Option<&Path>, b: Option<&Path>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same(a, b),
        _ => false,
    }
}

fn line_path(path: &Path) -> String {
    path.to_string_lossy().replace('\r', "\\r").replace('\n', "\\n")
}

fn browser_index(clients: &[Client], pid: i32) -> Option<usize> {
    clients.iter().position(|client| client.pid == pid && client.has_any_window())
}

enum Scope {
    All,
    From(Option<PathBuf>),
    Window { surface: u32, from: Option<PathBuf> },
}

enum Request {
    Version,
    List,
    Where(i32),
    WhereBytes(i32),
    Launch { pid: i32, token: Vec<u8>, path: PathBuf },
    Move { pid: i32, to: Option<PathBuf>, scope: Scope },
    Home(PathBuf),
}

#[derive(PartialEq, Eq)]
enum Binding {
    Program(Vec<u64>),
    From(Vec<u64>),
    Browser(Option<u64>),
    Window(Option<(u64, i32, u64)>),
}

impl Binding {
    fn accepts(&self, current: &Self) -> bool {
        if self != current {
            return false;
        }
        match self {
            Self::Program(ids) | Self::From(ids) => !ids.is_empty(),
            Self::Browser(id) => id.is_some(),
            Self::Window(binding) => binding.is_some(),
        }
    }
}

impl Request {
    fn launch(pid: i32, token: &str, path: PathBuf) -> Result<Self, &'static str> {
        if token.is_empty() || token.len() > 128 || !token.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) {
            return Err("error: invalid launch token\n");
        }
        if !path.is_absolute() {
            return Err("error: the launch's compositor is unavailable\n");
        }
        Ok(Self::Launch { pid, token: token.as_bytes().to_vec(), path })
    }

    fn parse(line: &str, home: &Path) -> Result<Self, &'static str> {
        let words: Vec<_> = line.split(' ').collect();
        let program = |word: &str| word.parse().map_err(|_| "error: no such program\n");
        let byte_path = |word: &str| decode_path(word).ok_or("error: invalid socket path\n");
        match words.as_slice() {
            ["version"] => Ok(Self::Version),
            ["list"] => Ok(Self::List),
            ["where", pid] => Ok(Self::Where(program(pid)?)),
            ["where-v4", pid] => Ok(Self::WhereBytes(program(pid)?)),
            ["launch", pid, token, path @ ..] if !path.is_empty() => Self::launch(program(pid)?, token, PathBuf::from(path.join(" "))),
            ["launch-v4", pid, token, path] => Self::launch(program(pid)?, token, byte_path(path)?),
            [verb @ ("move" | "move-v4"), pid, to, rest @ ..] if matches!(rest.len(), 0 | 2) && (*verb == "move" || rest.len() == 2) => {
                let pid = program(pid)?;
                let path = |word: &str| -> Result<Option<PathBuf>, &'static str> {
                    if word == "-" {
                        Ok(None)
                    } else {
                        let path = if *verb == "move-v4" { byte_path(word)? } else { PathBuf::from(word) };
                        Ok(place(path, home))
                    }
                };
                let to = path(to)?;
                let scope = match rest {
                    [] => Scope::All,
                    ["*", from] => Scope::From(path(from)?),
                    [surface, from] => Scope::Window { surface: surface.parse().map_err(|_| "error: no such window\n")?, from: path(from)? },
                    _ => unreachable!(),
                };
                Ok(Self::Move { pid, to, scope })
            }
            ["home", from] => Ok(Self::Home(PathBuf::from(from))),
            ["home-v4", from] => Ok(Self::Home(byte_path(from)?)),
            _ => Err("error: unknown request\n"),
        }
    }

    fn destination(&self) -> Option<&Path> {
        match self {
            Self::Launch { path, .. } => Some(path),
            Self::Move { to, .. } => to.as_deref(),
            _ => None,
        }
    }

    fn binding(&self, clients: &[Client]) -> Binding {
        match self {
            Self::Move { pid, scope: Scope::Window { surface, from }, .. } => {
                let here = |away: &Option<PathBuf>| same_place(from.as_deref(), away.as_deref());
                Binding::Window(clients.iter().filter(|c| c.pid == *pid).find_map(|c| c.window_binding(*surface, &here)))
            }
            Self::Move { pid, scope: Scope::From(from), .. } => {
                let mut ids: Vec<_> = clients
                    .iter()
                    .filter(|c| c.pid == *pid)
                    .flat_map(|c| std::iter::once(c).chain(&c.sides))
                    .filter(|c| same_place(from.as_deref(), c.away.as_deref()))
                    .map(|c| c.control_id)
                    .collect();
                ids.sort_unstable();
                Binding::From(ids)
            }
            Self::Move { pid, scope: Scope::All, .. } => Binding::Program(clients.iter().filter(|c| c.pid == *pid).map(|c| c.control_id).collect()),
            Self::Launch { pid, .. } => Binding::Browser(browser_index(clients, *pid).map(|index| clients[index].control_id)),
            _ => unreachable!("only requests with a destination are bound across turns"),
        }
    }

    fn connect_error(&self, timed_out: bool) -> String {
        match self {
            Self::Launch { .. } if timed_out => "error: timed out reaching the launch's compositor\n".into(),
            Self::Launch { .. } => "error: the launch's compositor is unavailable\n".into(),
            _ if timed_out => "error: timed out reaching the destination compositor\n".into(),
            _ => format!("error: nothing is listening at {}\n", line_path(self.destination().unwrap())),
        }
    }

    fn apply(self, clients: &mut [Client], home: &Path) -> String {
        match self {
            Self::Version => format!("ok {VERSION}\n"),
            Self::List => {
                let said = |c: &Client| c.away.as_deref().map_or_else(|| "-".to_owned(), line_path);
                let mut out = String::new();
                for c in clients.iter() {
                    out.push_str(&format!("{} {}\n", c.pid, said(c)));
                    for s in &c.sides {
                        out.push_str(&format!("{} {} window\n", c.pid, said(s)));
                    }
                }
                out.push('\n');
                out
            }
            Self::Where(pid) | Self::WhereBytes(pid) => {
                // A program like Chrome may have a connection without windows.
                match clients.iter().find(|c| c.pid == pid && c.has_any_window()).or_else(|| clients.iter().find(|c| c.pid == pid)) {
                    Some(c) => {
                        let path = c.away.as_deref().unwrap_or(home);
                        let field = if matches!(self, Self::WhereBytes(_)) { encode_path(path) } else { path.to_string_lossy().replace('\n', "\\n") };
                        format!("ok {field}\n")
                    }
                    None => "error: no such program\n".into(),
                }
            }
            Self::Launch { pid, token, path } => {
                let Some(index) = browser_index(clients, pid) else { return "error: no such program\n".into() };
                match clients[index].register_launch(token, place(path, home)) {
                    Ok(()) => "ok\n".into(),
                    Err(why) => format!("error: {why}\n"),
                }
            }
            Self::Move { pid, to, scope } => move_program(clients, pid, to, scope),
            Self::Home(from) => {
                let there = |c: &Client| c.away.as_ref().is_some_and(|a| same(a, &from));
                let mut n = 0;
                for c in clients.iter_mut() {
                    let mut any = false;
                    for s in c.sides.iter_mut().filter(|s| there(s)) {
                        any |= s.move_to(None).is_ok();
                    }
                    if there(c) {
                        any |= c.move_to(None).is_ok();
                    }
                    n += any as usize;
                }
                if n > 0 {
                    crate::log(format!("{n} program(s) back from the app_server at {}", line_path(&from)));
                }
                format!("ok {n}\n")
            }
        }
    }
}

fn move_program(clients: &mut [Client], pid: i32, to: Option<PathBuf>, scope: Scope) -> String {
    if !clients.iter().any(|c| c.pid == pid) {
        return "error: no such program\n".into();
    }
    let what = match scope {
        Scope::Window { surface, from } => {
            let here = |away: &Option<PathBuf>| same_place(from.as_deref(), away.as_deref());
            let Some(owner) = clients.iter_mut().find(|c| c.pid == pid && c.has_window(surface, &here)) else {
                return format!("error: it has no window whose surface is {surface} there\n");
            };
            if let Err(e) = owner.move_window(surface, &here, to.clone()) {
                return format!("error: {e}\n");
            }
            format!("its window (surface {surface})")
        }
        Scope::All | Scope::From(_) => {
            let here = |c: &Client| match &scope {
                Scope::From(from) => same_place(from.as_deref(), c.away.as_deref()),
                _ => true,
            };
            let mut selected = Vec::new();
            for (index, program) in clients.iter().enumerate().filter(|(_, c)| c.pid == pid) {
                for (side, client) in program.sides.iter().enumerate().map(|(side, client)| (Some(side), client)).chain(std::iter::once((None, program))) {
                    if here(client) {
                        if let Err(error) = client.check_move() {
                            return format!("error: {error}\n");
                        }
                        selected.push((index, side));
                    }
                }
            }
            if selected.is_empty() {
                return "error: no program connection on the source display\n".into();
            }
            for (index, side) in selected {
                let program = &mut clients[index];
                let client = if let Some(side) = side { &mut program.sides[side] } else { program };
                if let Err(error) = client.move_to(to.clone()) {
                    return format!("error: {error}\n");
                }
            }
            "it".to_owned()
        }
    };
    crate::log(format!("pid {pid}: {what} moved to the app_server at {}", to.as_deref().map_or_else(|| "its own".to_owned(), line_path)));
    "ok\n".into()
}

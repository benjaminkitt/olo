//! The proxy's control socket, `$XDG_RUNTIME_DIR/olo-wlproxy-PID.sock`:
//! moving programs between app_servers (`olo-screen take` and `give`).
//! A line a request, answered with a line (`list`: a line a program, then
//! an empty one), then the connection closes:
//!
//! - `list` → `PID UPSTREAM` for each program, UPSTREAM the socket of the
//!   app_server it is on (`-` for the proxy's own); and `PID UPSTREAM
//!   window` for each window of it on an app_server by a connection of
//!   its own (`client::split`).
//! - `version` → `ok 3`: this proxy moves one window and routes new launches. One from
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
//! Requests are small and answered at once, on the proxy's one thread;
//! a client that doesn't say its line within half a second is dropped.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use olo_protocol::UnixDeadlineStream;

use crate::client::Client;

/// Version 2 moves one window, version 3 also routes a new launch.
const VERSION: u32 = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);

pub struct Control {
    pub listener: UnixListener,
    path: PathBuf,
}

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
    Some(Control { listener, path })
}

pub fn remove(control: &Option<Control>) {
    if let Some(c) = control {
        let _ = std::fs::remove_file(&c.path);
    }
}

/// Answer whoever is waiting.
pub fn serve(control: &Control, clients: &mut [Client], home: &Path) {
    while let Ok((s, _)) = control.listener.accept() {
        serve_request(s, Instant::now() + REQUEST_TIMEOUT, clients, home);
    }
}

fn serve_request(s: UnixStream, deadline: Instant, clients: &mut [Client], home: &Path) {
    if s.set_nonblocking(false).and_then(|()| s.set_write_timeout(Some(REQUEST_TIMEOUT))).is_err() {
        return;
    }
    let mut stream = BufReader::new(UnixDeadlineStream::from_stream_until(s, deadline));
    let mut line = String::new();
    if stream.read_line(&mut line).and_then(|_| stream.get_ref().check_deadline()).is_err() || !line.ends_with('\n') {
        return;
    }
    let mut s = stream.into_inner().into_stream();
    let answer = answer(line.trim(), clients, home, deadline);
    let _ = s.write_all(answer.as_bytes());
}

fn same(a: &Path, b: &Path) -> bool {
    a == b || std::fs::canonicalize(a).ok().zip(std::fs::canonicalize(b).ok()).is_some_and(|(a, b)| a == b)
}

fn answer(line: &str, clients: &mut [Client], home: &Path, deadline: Instant) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    // An app_server by its socket; None, the proxy's own (`-`).
    let place = |path: &str| -> Option<PathBuf> {
        let path = PathBuf::from(path);
        (path.as_os_str() != "-" && !same(&path, home)).then_some(path)
    };
    let said = |away: &Option<PathBuf>| away.as_ref().map_or("-".to_owned(), |p| p.display().to_string());
    let connect = |path: &Path| UnixDeadlineStream::connect_until(path, deadline).map(drop);
    match words.as_slice() {
        ["list"] => {
            let mut out = String::new();
            for c in clients.iter() {
                out.push_str(&format!("{} {}\n", c.pid, said(&c.away)));
                for s in &c.sides {
                    out.push_str(&format!("{} {} window\n", c.pid, said(&s.away)));
                }
            }
            out.push('\n');
            out
        }
        ["version"] => format!("ok {VERSION}\n"),
        ["launch", pid, token, path @ ..] if !path.is_empty() => {
            let Ok(pid) = pid.parse::<i32>() else { return "error: no such program\n".into() };
            if token.is_empty() || token.len() > 128 || !token.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) {
                return "error: invalid launch token\n".into();
            }
            let path = PathBuf::from(path.join(" "));
            if !path.is_absolute() {
                return "error: the launch's compositor is unavailable\n".into();
            }
            if let Err(e) = connect(&path) {
                return if e.kind() == std::io::ErrorKind::TimedOut { "error: timed out reaching the launch's compositor\n" } else { "error: the launch's compositor is unavailable\n" }.into();
            }
            let Some(browser) = clients.iter_mut().find(|c| c.pid == pid && c.has_any_window()) else { return "error: no such program\n".into() };
            match browser.register_launch(token.as_bytes().to_vec(), place(&path.to_string_lossy())) {
                Ok(()) => "ok\n".into(),
                Err(why) => format!("error: {why}\n"),
            }
        }
        ["where", pid] => match pid.parse::<i32>().ok().and_then(|pid| {
            // A program like Chrome can hold more than one Wayland connection
            // (Ozone + GTK); prefer the one that actually owns a window.
            clients.iter().find(|c| c.pid == pid && c.has_any_window()).or_else(|| clients.iter().find(|c| c.pid == pid))
        }) {
            Some(c) => format!("ok {}\n", c.away.as_deref().unwrap_or(home).display()),
            None => "error: no such program\n".into(),
        },
        ["move", pid, to, rest @ ..] if matches!(rest.len(), 0 | 2) => {
            let Ok(pid) = pid.parse::<i32>() else { return "error: no such program\n".into() };
            let to = place(to);
            if let Some(t) = &to
                && let Err(e) = connect(t)
            {
                if e.kind() == std::io::ErrorKind::TimedOut {
                    return "error: timed out reaching the destination compositor\n".into();
                }
                return format!("error: nothing is listening at {}\n", t.display());
            }
            let mut found = false;
            match rest {
                // One window: only the connection of `pid` that owns `surface`
                // on `from` moves it (programs like Chrome hold a second
                // Wayland connection for GTK that has none of their windows).
                [surface, from] if *surface != "*" => {
                    let Ok(surface) = surface.parse::<u32>() else { return "error: no such window\n".into() };
                    let from = place(from);
                    let here = |away: &Option<PathBuf>| match (&from, away) {
                        (None, None) => true,
                        (Some(f), Some(a)) => same(f, a),
                        _ => false,
                    };
                    let mut owner = None;
                    for c in clients.iter_mut().filter(|c| c.pid == pid) {
                        found = true;
                        if owner.is_none() && c.has_window(surface, &here) {
                            owner = Some(c);
                        }
                    }
                    if !found {
                        return "error: no such program\n".into();
                    }
                    let Some(c) = owner else { return format!("error: it has no window whose surface is {surface} there\n") };
                    if let Err(e) = c.move_window(surface, &here, to.clone()) {
                        return format!("error: {e}\n");
                    }
                }
                _ => {
                    for c in clients.iter_mut().filter(|c| c.pid == pid) {
                        found = true;
                        let moved = match rest {
                            // All of it, wherever its windows are.
                            [] => c.sides.iter_mut().try_for_each(|s| s.move_to(to.clone())).and_then(|()| c.move_to(to.clone())),
                            ["*", from] => {
                                let from = place(from);
                                let here = |away: &Option<PathBuf>| match (&from, away) {
                                    (None, None) => true,
                                    (Some(f), Some(a)) => same(f, a),
                                    _ => false,
                                };
                                let sides = c.sides.iter_mut().filter(|s| here(&s.away)).try_for_each(|s| s.move_to(to.clone()));
                                sides.and_then(|()| if here(&c.away) { c.move_to(to.clone()) } else { Ok(()) })
                            }
                            _ => unreachable!(),
                        };
                        if let Err(e) = moved {
                            return format!("error: {e}\n");
                        }
                    }
                    if !found {
                        return "error: no such program\n".into();
                    }
                }
            }
            let what = match rest {
                [surface, _] if *surface != "*" => format!("its window (surface {surface})"),
                _ => "it".to_owned(),
            };
            crate::log(format!("pid {pid}: {what} moved to the app_server at {}", to.as_ref().map_or("its own".to_owned(), |t| t.display().to_string())));
            "ok\n".into()
        }
        ["home", from] => {
            let from = PathBuf::from(from);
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
                crate::log(format!("{n} program(s) back from the app_server at {}", from.display()));
            }
            format!("ok {n}\n")
        }
        _ => "error: unknown request\n".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read as _, os::linux::net::SocketAddrExt as _, os::unix::net::SocketAddr, sync::mpsc, thread};

    #[test]
    fn deadlines_destination_checks_stop_when_the_request_budget_has_expired() {
        let home = Path::new("/unused");
        let target = Path::new("/olo-wlproxy-fixture.sock");
        let expired = Instant::now() - Duration::from_millis(10);
        for request in [format!("move 0 {}", target.display()), format!("launch 0 fixture {}", target.display())] {
            let result = answer(&request, &mut [], home, expired);
            assert!(result.contains("timed out"), "destination validation ran after its deadline: {result}");
        }
        assert_eq!(answer("version", &mut [], home, Instant::now() + REQUEST_TIMEOUT), format!("ok {VERSION}\n"));
    }

    #[test]
    fn control_requires_a_terminated_request_line() {
        let exchange = |request: &[u8]| {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(request).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            serve_request(server, Instant::now() + Duration::from_secs(5), &mut [], Path::new("/unused"));
            let mut reply = String::new();
            client.read_to_string(&mut reply).unwrap();
            reply
        };
        assert_eq!(exchange(b"version\r\n"), format!("ok {VERSION}\n"));
        assert_eq!(exchange(b"version"), "", "dispatch accepted an incomplete request line");
    }

    #[test]
    fn a_control_request_has_one_deadline_for_its_whole_line() {
        let name = format!("olo-proxy-test-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut slow = UnixStream::connect_addr(&addr).unwrap();
        let mut regular = UnixStream::connect_addr(&addr).unwrap();
        slow.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        regular.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        slow.write_all(b"v").unwrap();
        regular.write_all(b"version\n").unwrap();
        let control = Control { listener, path: PathBuf::new() };
        let (accepted, ready) = mpsc::channel();
        let answer_requests = thread::spawn(move || {
            let home = Path::new("/unused");
            let (socket, _) = control.listener.accept().unwrap();
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            accepted.send(()).unwrap();
            serve_request(socket, deadline, &mut [], home);
            serve(&control, &mut [], home);
        });
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        for bytes in [b"e", b"r", b"s", b"i", b"o", b"n", b"\n"] {
            thread::sleep(Duration::from_millis(100));
            if slow.write_all(bytes).is_err() {
                break;
            }
        }
        let mut expired = String::new();
        if let Err(e) = slow.read_to_string(&mut expired) {
            assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset);
        }
        let mut version = String::new();
        regular.read_to_string(&mut version).unwrap();
        answer_requests.join().unwrap();
        assert!(expired.is_empty(), "a late request received {expired:?}");
        assert_eq!(version, format!("ok {VERSION}\n"));
    }
}

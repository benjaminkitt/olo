//! Whether a program is in the person's real session: the one on a seat,
//! in front of them, where a prompt for the administrator's password, a
//! finger or a face has someone to answer it. A test's session and an
//! agent's screen are sessions too, with nobody there.
//!
//! On a seat, olo-session writes its display to [`real_session_file`]
//! at startup and after an upgrade. When it ends, it restores the
//! previous login's display if that session is still running. The
//! last logout clears the file. A program is in the real session if
//! it runs on the display the file names,
//! however it came to be started. It used to go by a variable handed
//! down from olo-session alone (`OLO_REAL_SESSION`), which whatever
//! wasn't its descendant by an unbroken line of environments didn't
//! have: app_server was started a few lines before the variable was set,
//! so the palette it started, and every program opened from the palette,
//! were told they weren't at the computer. Olo Doctor's fixes and
//! Preferences' GPU settings refused to ask for the administrator there
//! (Ben, 2026-11-12: "it should just ask me for the elevated perms").
//! The variable still counts where no session has said (one from before
//! the file, a program with no display of its own).

use std::{
    io,
    path::{Path, PathBuf},
};

/// Exact end of an Agent Screen's launch log after exhausting its restarts.
pub const SCREEN_RESTART_LIMIT: &[u8] = b"\nolo-session: the window server reached its restart limit\n";

/// What a real session keeps in the runtime folder while it runs: its
/// display's name ("wayland-1") and its process id, a line each.
pub fn real_session_file() -> PathBuf {
    crate::runtime_dir().join("olo-real-session")
}

/// An Agent Screen can start before the first login. Reserve the empty mark
/// that logout would leave so a watcher can follow this file directly,
/// without waking on every change in the shared runtime directory.
pub fn agent_session_watch() -> Option<PathBuf> {
    if crate::screen().is_none() || std::env::var_os("OLO_TEST_DESKTOP").is_some() {
        return None;
    }
    let path = real_session_file();
    reserve_mark(&path);
    Some(path)
}

fn reserve_mark(path: &Path) {
    use std::os::unix::fs::OpenOptionsExt;

    // A concurrent login may already have installed a mark. Never open it
    // for writing. A failed reservation still allows a watch for creation.
    let _ = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
}

/// Olo sessions still using the graphical session. The last one named
/// the active display in olo-real-session. Keep that file at two lines
/// so a program started before an upgrade can still read it.
struct Logins {
    _lock: std::fs::File,
    path: PathBuf,
    live: Vec<Login>,
}

struct Login {
    display: String,
    pid: u32,
    started: u64,
}

impl Logins {
    fn open(mark: &Path) -> io::Result<Self> {
        use std::fs::TryLockError;
        use std::time::{Duration, Instant};

        // Replacing the mark changes its inode. All writers lock the
        // same separate file, which stays put through those changes.
        std::fs::create_dir_all(mark.parent().unwrap())?;
        let lock = mark.with_extension("lock");
        reserve_mark(&lock);
        let (held, _) = crate::hold(&lock)?.ok_or(io::ErrorKind::InvalidData)?;
        let lock = held.to_write()?;
        let until = Instant::now() + Duration::from_secs(2);
        let mut nap = Duration::from_millis(1);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    std::thread::sleep(nap.min(left));
                    nap = (nap * 2).min(Duration::from_millis(100));
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        let path = mark.with_extension("logins");
        let mut logins = Self { _lock: lock, path, live: Vec::new() };
        match crate::hold(mark)? {
            Some((_, text)) if !text.is_empty() => {
                let (display, pid) = parse(&text).ok_or(io::ErrorKind::InvalidData)?;
                logins.read(display, pid)?;
            }
            None if mark.symlink_metadata().is_ok_and(|m| m.is_file()) => return Err(io::ErrorKind::InvalidData.into()),
            _ => {}
        }
        Ok(logins)
    }

    fn read(&mut self, display: String, current: u32) -> io::Result<()> {
        let invalid = io::ErrorKind::InvalidData;
        if let Some((_, text)) = crate::hold(&self.path)? {
            for line in text.lines() {
                let mut fields = line.splitn(3, ' ');
                let pid = fields.next().and_then(|s| s.parse().ok()).ok_or(invalid)?;
                let started = fields.next().and_then(|s| s.parse().ok()).ok_or(invalid)?;
                let name = fields.next().filter(|s| !s.is_empty() && !s.contains('/')).ok_or(invalid)?;
                if let Some((now, program)) = crate::dbus_service::process(pid)?
                    && now == started
                    && program == "olo-session"
                {
                    self.live.push(Login { display: name.to_owned(), pid, started });
                }
                // A login that could not publish its mark does not count.
                if current == pid && display == name {
                    return Ok(());
                }
            }
        } else if !matches!(self.path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            return Err(invalid.into());
        }

        // A session started by an earlier release has only the public
        // mark and the PID file written when it bound the display.
        self.live.clear();
        if let Some((started, program)) = crate::dbus_service::process(current)?
            && program == "olo-session"
        {
            if current != std::process::id() && display_pid(&display) != i32::try_from(current).ok() {
                return Err(invalid.into());
            }
            self.live.push(Login { display, pid: current, started });
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        use std::fmt::Write;
        let mut text = String::new();
        for login in &self.live {
            writeln!(text, "{} {} {}", login.pid, login.started, login.display).unwrap();
        }
        crate::replace_file(&self.path, text.as_bytes())
    }
}

/// This process is the real session on `display` (olo-session's to say).
pub fn mark_real(display: &str) -> io::Result<()> {
    if display.is_empty() || display.contains(['/', '\n', '\r', '\0']) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = real_session_file();
    let unverified = |e: io::Error| io::Error::new(io::ErrorKind::InvalidData, format!("could not verify the active Olo sessions: {e}"));
    let mut sessions = Logins::open(&path).map_err(unverified)?;
    let pid = std::process::id();
    let (started, _) = crate::dbus_service::process(pid).map_err(unverified)?.ok_or(io::ErrorKind::InvalidData)?;
    sessions.live.retain(|s| s.pid != pid && s.display != display);
    sessions.live.push(Login { display: display.to_owned(), pid, started });
    sessions.save()?;
    mark_at(&path, display)
}

/// This process is ending. A session it replaced may still be running.
pub fn unmark_real() -> io::Result<()> {
    let path = real_session_file();
    let mut sessions = Logins::open(&path)?;
    sessions.live.retain(|s| s.pid != std::process::id());
    // Publish the older display first. If this process exits before
    // saving, the next writer stops reading the list at that display.
    unmark_at(&path, sessions.live.last(), || ())?;
    sessions.save()
}

fn mark_at(path: &Path, display: &str) -> std::io::Result<()> {
    // (Whole or not at all: read by every program that asks.)
    crate::replace_file(path, format!("{display}\n{}\n", std::process::id()).as_bytes())
}

/// (`looked` runs once the mark was read, before it is emptied: a test's way
/// in.)
fn unmark_at(path: &Path, previous: Option<&Login>, looked: impl FnOnce()) -> io::Result<()> {
    let Some((mark, text)) = crate::hold(path)? else { return Ok(()) };
    looked();
    if parse(&text).is_some_and(|(_, pid)| pid == std::process::id()) {
        // An older release may have installed its mark without taking
        // the lock. Only change the file that we read.
        let mark = mark.to_write()?;
        let len = if let Some(login) = previous {
            use std::os::unix::fs::FileExt;
            let replacement = format!("{}\n{}\n", login.display, login.pid);
            mark.write_all_at(replacement.as_bytes(), 0)?;
            replacement.len()
        } else {
            0
        };
        mark.set_len(len as u64)?;
    }
    Ok(())
}

fn read(path: &Path) -> Option<(String, u32)> {
    parse(&crate::hold(path).ok()??.1)
}

fn parse(mark: &str) -> Option<(String, u32)> {
    let mut lines = mark.lines();
    let display = lines.next().filter(|d| !d.is_empty())?.to_owned();
    Some((display, lines.next()?.trim().parse().ok()?))
}

/// The display of the real session running here, if one is: its mark is
/// there and the process that made it still is olo-session (a mark left
/// by one that crashed says nothing).
pub fn real_display() -> Option<String> {
    real_session().map(|(display, _)| display)
}

/// Whether the real session running here is another process than this one.
pub fn another_is_real() -> bool {
    real_session().is_some_and(|(_, pid)| pid != std::process::id())
}

fn real_session() -> Option<(String, u32)> {
    let (display, pid) = read(&real_session_file())?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    (comm.trim() == "olo-session").then_some((display, pid))
}

/// The display this program is on, as its environment says: its
/// session's socket's (`OLO_SOCKET`, "…/olo-wayland-1.sock"), else
/// `WAYLAND_DISPLAY`'s name.
pub fn own_display() -> Option<String> {
    display_of(std::env::var("OLO_SOCKET").ok().as_deref(), std::env::var("WAYLAND_DISPLAY").ok().as_deref())
}

/// The running olo-session for this display. The session writes its file after
/// binding the display and keeps the same PID across an in-place upgrade.
pub fn display_session_pid() -> Option<i32> {
    let display = own_display().or_else(real_display)?;
    display_pid(&display)
}

fn display_pid(display: &str) -> Option<i32> {
    if Path::new(display).file_name()?.to_str()? != display {
        return None;
    }
    let path = crate::runtime_dir().join(format!("olo-session-{display}.pid"));
    let (_, text) = crate::hold(&path).ok()??;
    let pid: i32 = text.trim().parse().ok()?;
    if pid <= 1 {
        return None;
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    (comm.trim_end() == "olo-session").then_some(pid)
}

fn display_of(socket: Option<&str>, wayland: Option<&str>) -> Option<String> {
    let name = |p: &str| std::path::Path::new(p).file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let from_socket = socket.and_then(name).and_then(|n| Some(n.strip_prefix("olo-")?.strip_suffix(".sock")?.to_owned()));
    from_socket.or_else(|| wayland.filter(|w| !w.is_empty()).and_then(name))
}

/// Whether this program is in the person's real session (agent screens
/// aside: `olo_system::env::at_the_computer` for that).
pub fn real() -> bool {
    decide(real_display().as_deref(), own_display().as_deref(), std::env::var_os("OLO_REAL_SESSION").is_some())
}

/// By the display, where the session has said which is the person's and
/// this program is on one; else by what it was handed (`handed`:
/// `OLO_REAL_SESSION`).
fn decide(real: Option<&str>, mine: Option<&str>, handed: bool) -> bool {
    match (real, mine) {
        (Some(real), Some(mine)) => real == mine,
        _ => handed,
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_the_display_where_the_session_says_which_is_the_persons() {
        // Started by something that never had the variable (the palette
        // under an app_server started before it was set): on the
        // person's display all the same.
        assert!(decide(Some("wayland-1"), Some("wayland-1"), false));
        // A test's session or an agent's screen, whatever was handed
        // down from the shell that started it.
        assert!(!decide(Some("wayland-1"), Some("wayland-4"), true));
        // No session has said (an older one), or no display of its own:
        // what it was handed.
        assert!(decide(None, Some("wayland-1"), true));
        assert!(!decide(None, Some("wayland-1"), false));
        assert!(decide(Some("wayland-1"), None, true));
        assert!(!decide(Some("wayland-1"), None, false));
    }

    #[test]
    fn a_programs_display() {
        assert_eq!(display_of(Some("/run/user/1000/olo-wayland-1.sock"), Some("wayland-9")).as_deref(), Some("wayland-1"));
        assert_eq!(display_of(None, Some("wayland-2")).as_deref(), Some("wayland-2"));
        assert_eq!(display_of(None, Some("/run/user/1000/wayland-3")).as_deref(), Some("wayland-3"));
        assert_eq!(display_of(Some("/somewhere/else.sock"), Some("wayland-2")).as_deref(), Some("wayland-2"));
        assert_eq!(display_of(None, Some("")), None);
        assert_eq!(display_of(None, None), None);
    }

    #[test]
    fn only_a_regular_pid_file_names_the_displays_session() {
        use std::{
            os::unix::fs::symlink,
            process::Command,
            time::{Duration, Instant},
        };
        let name = "session::tests::only_a_regular_pid_file_names_the_displays_session";
        let invocation = test_invocation::Invocation { marker: "OLO_TEST_SESSION_PID", test: name, args: &["--exact", name] };
        if invocation.is_child() {
            let path = crate::runtime_dir().join("olo-session-wayland-test.pid");
            let pid = std::process::id();
            std::fs::write(&path, format!("{pid}\n")).unwrap();
            assert_eq!(display_session_pid(), Some(pid as i32));
            let target = path.with_extension("other");
            std::fs::rename(&path, &target).unwrap();
            symlink(target, &path).unwrap();
            assert_eq!(display_session_pid(), None);
            std::fs::remove_file(&path).unwrap();
            rustix::fs::mkfifoat(rustix::fs::CWD, &path, rustix::fs::Mode::RUSR).unwrap();
            assert_eq!(display_session_pid(), None);
            return;
        }

        // Linux names the process after the path used to start it.
        let dir = crate::test_dir::new("xdg-session-");
        let program = dir.path().join("olo-session");
        symlink(std::env::current_exe().unwrap(), &program).unwrap();
        let mut child = invocation.prepare(Command::new(program).env_clear()).env("XDG_RUNTIME_DIR", dir.path()).env("WAYLAND_DISPLAY", "wayland-test").spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "private session failed with {status}");
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the session waited on its PID file");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_mark_is_its_makers() {
        let dir = crate::test_dir::new("xdg-session-");
        let path = dir.path().join("olo-real-session");
        reserve_mark(&path);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        assert_eq!(read(&path), None);
        mark_at(&path, "wayland-1").unwrap();
        reserve_mark(&path);
        assert_eq!(read(&path), Some(("wayland-1".to_owned(), std::process::id())));
        // Another session's (a later login's) isn't ours to take away.
        std::fs::write(&path, "wayland-1\n1\n").unwrap();
        unmark_at(&path, None, || ()).unwrap();
        assert_eq!(read(&path), Some(("wayland-1".to_owned(), 1)));
        // Nor hidden, where it comes as this one looks: it is there from then
        // on. (Any name that comes or goes changes the folder's own time.)
        mark_at(&path, "wayland-0").unwrap();
        let folder = std::fs::File::open(dir.path()).unwrap();
        let long_ago = std::time::SystemTime::UNIX_EPOCH;
        let previous = Login { display: "wayland-2".into(), pid: 3, started: 1 };
        unmark_at(&path, Some(&previous), || {
            crate::replace_file(&path, b"wayland-1\n1\n").unwrap();
            folder.set_modified(long_ago).unwrap();
        })
        .unwrap();
        assert_eq!(read(&path), Some(("wayland-1".to_owned(), 1)));
        assert_eq!(folder.metadata().unwrap().modified().unwrap(), long_ago);
        mark_at(&path, "wayland-0").unwrap();
        unmark_at(&path, None, || ()).unwrap();
        assert_eq!(read(&path), None);
        // Half a mark says nothing.
        std::fs::write(&path, "wayland-1\n").unwrap();
        assert_eq!(read(&path), None);
        std::fs::write(&path, "").unwrap();
        assert_eq!(read(&path), None);
    }
}

//! Whether a program is in the person's real session: the one on a seat,
//! in front of them, where a prompt for the administrator's password, a
//! finger or a face has someone to answer it. A test's session and an
//! agent's screen are sessions too, with nobody there.
//!
//! The session says which display is the person's, in a file
//! ([`real_session_file`]: olo-session on a seat writes it as it starts
//! and as it resumes after an upgrade, and empties it as it ends), and
//! a program is in the real session if that's the display it is on,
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

use std::path::{Path, PathBuf};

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

/// This process is the real session on `display` (olo-session's to say).
pub fn mark_real(display: &str) -> std::io::Result<()> {
    mark_at(&real_session_file(), display)
}

/// This process's mark says nothing any more (another session's is left
/// alone).
pub fn unmark_real() -> std::io::Result<()> {
    unmark_at(&real_session_file(), || ())
}

fn mark_at(path: &Path, display: &str) -> std::io::Result<()> {
    // (Whole or not at all: read by every program that asks.)
    crate::replace_file(path, format!("{display}\n{}\n", std::process::id()).as_bytes())
}

/// (`looked` runs once the mark was read, before it is emptied: a test's way
/// in.)
fn unmark_at(path: &Path, looked: impl FnOnce()) -> std::io::Result<()> {
    let Some((mark, text)) = crate::hold(path)? else { return Ok(()) };
    looked();
    if parse(&text).is_some_and(|(_, pid)| pid == std::process::id()) {
        mark.to_write()?.set_len(0)?;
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
    if std::path::Path::new(&display).file_name()?.to_str()? != display.as_str() {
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
        unmark_at(&path, || ()).unwrap();
        assert_eq!(read(&path), Some(("wayland-1".to_owned(), 1)));
        // Nor hidden, where it comes as this one looks: it is there from then
        // on. (Any name that comes or goes changes the folder's own time.)
        mark_at(&path, "wayland-0").unwrap();
        let folder = std::fs::File::open(dir.path()).unwrap();
        let long_ago = std::time::SystemTime::UNIX_EPOCH;
        unmark_at(&path, || {
            crate::replace_file(&path, b"wayland-1\n1\n").unwrap();
            folder.set_modified(long_ago).unwrap();
        })
        .unwrap();
        assert_eq!(read(&path), Some(("wayland-1".to_owned(), 1)));
        assert_eq!(folder.metadata().unwrap().modified().unwrap(), long_ago);
        mark_at(&path, "wayland-0").unwrap();
        unmark_at(&path, || ()).unwrap();
        assert_eq!(read(&path), None);
        // Half a mark says nothing.
        std::fs::write(&path, "wayland-1\n").unwrap();
        assert_eq!(read(&path), None);
        std::fs::write(&path, "").unwrap();
        assert_eq!(read(&path), None);
    }
}

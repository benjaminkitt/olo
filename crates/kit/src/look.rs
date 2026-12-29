//! A look at a file in the Viewer, over a window of the app's own (Quick Look for a
//! window that isn't Tracker's: the file panel's Space, Olo Agent Armada's host files).
//!
//! The Viewer runs as `olo-viewer --look --follow --over=HANDLE PATH`: it opens over the
//! window exported as `HANDLE`, and talks with the app through two pipes. Each path written
//! to its stdin (a UTF-8 line) is shown next. The end of its stdin puts it away, once a save
//! it has under way is done. On its stdout, a line `step -1` or `step 1` asks for the file
//! before or after, and `showing PATH` says that it has gone on to that file and needs none
//! it was given before it.
//!
//! The Viewer's process, its pipes and what goes with each file shown belong to a thread of
//! the look's own, so the app waits for none of them. It is put away when the [`Look`] is
//! closed or dropped.
//!
//! A look at a copy the app deletes afterwards is [`Look::open_copy`]: anything changed in
//! the copy would be lost with it, so that look changes nothing. The copy is deleted by what
//! is given with it (`kept`), which the look drops once the Viewer needs the file no longer:
//! it shows a later one, with no save of this one under way, or it has ended.

use std::io::{BufRead as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

/// What a look says to its app, on the look's thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Said {
    /// One of its arrows: the file so many on (-1, 1).
    Step(isize),
    /// The Viewer couldn't be started, and nothing shows.
    NotStarted,
}

/// What goes with a file shown, dropped once the Viewer needs the file no longer.
type Kept = Box<dyn Send>;

/// What a look's thread is told: by the app, or by the Viewer through its stdout.
enum Told {
    Show(String, Kept),
    PutAway,
    Line(String),
    Ended,
}

/// A look under way.
pub struct Look {
    to: Sender<Told>,
    up: Arc<AtomicBool>,
}

impl Look {
    /// Whether this computer has the Viewer to look with.
    pub fn available() -> bool {
        olo_xdg::find_program("olo-viewer").is_some()
    }

    /// `path` shown in the Viewer, over the window exported as `over` (none: where a new
    /// window opens), `said` called with what it says. None where there is no Viewer or the
    /// path isn't one it reads (not UTF-8, or with a line break in it).
    pub fn open(path: &Path, over: Option<&str>, said: impl Fn(Said) + Send + 'static) -> Option<Look> {
        Look::start(Some(olo_xdg::find_program("olo-viewer")?), path, over, None, Box::new(()), said)
    }

    /// File panels answer Space on the window thread. Let the look's
    /// worker search for Viewer and report a missing one through `said`.
    pub(crate) fn open_from_panel(path: &Path, over: Option<&str>, said: impl Fn(Said) + Send + 'static) -> Option<Look> {
        Look::start(None, path, over, None, Box::new(()), said)
    }

    /// [`Look::open`] for a file that isn't the person's own to change where it is, such as
    /// a copy fetched from a host (`--view-only`). The Viewer shows, plays, finds, copies
    /// and zooms as ever, and its Save As… and Export Flattened PDF… write a new file,
    /// offered in the person's home folder. What would change the file shown, or hand on
    /// where it is, is dimmed: Save, the Image menu, Trim…, Edit Video…, a PDF's fields and
    /// tools, Open…, Open in Tracker and Play On.
    ///
    /// `kept` goes with the file ([`Look::show`]). The Viewer holds `lock` open as long as it
    /// runs, though the app may have ended by then: a lock on the folder of the copies says
    /// that they are still in use.
    pub fn open_copy(path: &Path, kept: impl Send + 'static, lock: Option<OwnedFd>, over: Option<&str>, said: impl Fn(Said) + Send + 'static) -> Option<Look> {
        Look::start(Some(olo_xdg::find_program("olo-viewer")?), path, over, Some(lock), Box::new(kept), said)
    }

    /// `copy`: it only shows, and the lock it holds.
    fn start(program: Option<PathBuf>, path: &Path, over: Option<&str>, copy: Option<Option<OwnedFd>>, kept: Kept, said: impl Fn(Said) + Send + 'static) -> Option<Look> {
        let first = line_of(path)?.to_owned();
        let over = over.map(|h| format!("--over={h}"));
        let (to, told) = channel();
        let look = Look { to: to.clone(), up: Arc::new(AtomicBool::new(true)) };
        let up = look.up.clone();
        std::thread::Builder::new()
            .name("look".into())
            .spawn(move || {
                let program = program.or_else(|| olo_xdg::find_program("olo-viewer"));
                if !up.load(Ordering::Acquire) {
                    return;
                }
                let Some(program) = program else {
                    up.store(false, Ordering::Release);
                    return said(Said::NotStarted);
                };
                let mut viewer = Command::new(program);
                viewer.args(["--look", "--follow"]).args(copy.is_some().then_some("--view-only")).args(over).arg(&first).stdin(Stdio::piped()).stdout(Stdio::piped());
                if let Some(lock) = copy.flatten() {
                    // SAFETY: the closure owns the descriptor across the fork.
                    unsafe { viewer.pre_exec(move || if libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, 0) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }) };
                }
                let started = run(viewer, (first, kept), to, &told, &said);
                up.store(false, Ordering::Release);
                if !started {
                    said(Said::NotStarted);
                }
            })
            .ok()?;
        Some(look)
    }

    /// Whether the Viewer is still up (the person may have closed it).
    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    /// `path` shown next, where it isn't already: false where the Viewer has gone, or can't
    /// read the path. `kept` is dropped once the Viewer needs the file no longer.
    pub fn show(&self, path: &Path, kept: impl Send + 'static) -> bool {
        line_of(path).is_some_and(|line| self.is_up() && self.to.send(Told::Show(line.to_owned(), Box::new(kept))).is_ok())
    }

    /// The Viewer put away: whether it was still up.
    pub fn close(self) -> bool {
        self.is_up()
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        self.up.store(false, Ordering::Release);
        let _ = self.to.send(Told::PutAway);
    }
}

/// The Viewer run, shown `first` and each file it is told to show after it, till it ends:
/// false where it couldn't be started.
fn run(mut viewer: Command, first: (String, Kept), to: Sender<Told>, told: &Receiver<Told>, said: &dyn Fn(Said)) -> bool {
    // (Its hearing first: with no thread for that, no Viewer is started that nothing would
    // know the end of.)
    let (speaks, hears) = channel::<std::process::ChildStdout>();
    let hearing = std::thread::Builder::new().name("look says".into()).spawn(move || {
        for line in hears.recv().into_iter().flat_map(|out| std::io::BufReader::new(out).lines().map_while(Result::ok)) {
            let _ = to.send(Told::Line(line));
        }
        let _ = to.send(Told::Ended);
    });
    let mut child = match hearing.and_then(|_| viewer.spawn()) {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!("the Viewer couldn't be started for a look: {e}");
            return false;
        }
    };
    let mut stdin = child.stdin.take();
    if let Some(out) = child.stdout.take() {
        let _ = speaks.send(out);
    }
    let mut shown = std::collections::VecDeque::from([first]);
    for told in told {
        match told {
            Told::Show(line, kept) => {
                if shown.back().is_none_or(|(last, _)| *last != line)
                    && let Some(stdin) = &mut stdin
                {
                    // (Refused by one that is ending, which is heard of next.)
                    let _ = writeln!(stdin, "{line}").and_then(|()| stdin.flush());
                }
                shown.push_back((line, kept));
            }
            Told::PutAway => stdin = None,
            Told::Line(line) => {
                if let Some(path) = line.strip_prefix("showing ") {
                    if let Some(at) = shown.iter().rposition(|(shown, _)| shown == path) {
                        shown.drain(..at);
                    }
                } else if let Some(by) = line.strip_prefix("step ").and_then(|n| n.trim().parse().ok()) {
                    said(Said::Step(by));
                }
            }
            Told::Ended => break,
        }
    }
    drop(stdin);
    let _ = child.wait();
    true
}

/// `path` as the Viewer reads a line: UTF-8, no line break, nothing at its end it trims.
fn line_of(path: &Path) -> Option<&str> {
    path.to_str().filter(|s| !s.contains(['\r', '\n']) && s.trim_end() == *s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::mpsc::RecvTimeoutError;

    /// Ends a test that would wait for ever.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    /// What goes with each file (a copy, deleted by it) stays till the Viewer needs the file
    /// no longer: till it says it has gone on to the next, or, put away, till it has ended,
    /// however long a save takes it. A Viewer that can't be started is said, and keeps
    /// nothing. (Faults: the Viewer was killed as it saved, and the copy it read went as the
    /// next was asked for.)
    #[test]
    fn a_copy_stays_till_the_viewer_needs_it_no_longer() {
        // (Alone in its program: one that another test starts as the stand-in is written has
        // that open to write till it runs, and the stand-in can't be run meanwhile.)
        if crate::lint::own_program("look::tests::a_copy_stays_till_the_viewer_needs_it_no_longer").is_some() {
            return;
        }
        let dir = crate::test_dir::new("look-");
        let at = |name: &str| dir.path().join(name);
        // (A stand-in: it goes on to the next file, and ends, once the test lets it.)
        let viewer = at("viewer");
        let go = at("go");
        std::fs::write(
            &viewer,
            format!("#!/bin/sh\nshift $(($# - 1))\necho \"showing $1\"\nwhile read -r next; do read -r _ < '{go}'; echo \"showing $next\"; done\nread -r _ < '{go}'\n", go = go.display()),
        )
        .unwrap();
        std::fs::set_permissions(&viewer, std::fs::Permissions::from_mode(0o755)).unwrap();
        let name = std::ffi::CString::new(go.to_str().unwrap()).unwrap();
        // SAFETY: a path ending in NUL, in this test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // (Open both ways, which waits for no reader: one that never comes is what the guards
        // below are for.)
        let mut told = std::fs::OpenOptions::new().read(true).write(true).open(&go).unwrap();
        let mut lets_go = || told.write_all(b"go\n").unwrap();

        let kept = || {
            let (kept, gone) = channel::<()>();
            (kept, gone)
        };
        let ((first, first_gone), (second, second_gone)) = (kept(), kept());
        let look = Look::start(Some(viewer.clone()), &at("a.txt"), None, Some(None), Box::new(first), |_| ()).unwrap();
        assert!(look.show(&at("b.txt"), second), "the Viewer isn’t up");
        assert_eq!(first_gone.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "gone before the next was shown");
        lets_go();
        assert_eq!(first_gone.recv_timeout(HANG_GUARD), Err(RecvTimeoutError::Disconnected), "kept though the next is shown");
        assert!(look.close(), "the Viewer isn’t up");
        assert_eq!(second_gone.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "gone before the Viewer ended");
        lets_go();
        assert_eq!(second_gone.recv_timeout(HANG_GUARD), Err(RecvTimeoutError::Disconnected), "kept though the Viewer has ended");

        std::fs::set_permissions(&viewer, std::fs::Permissions::from_mode(0o644)).unwrap();
        let ((copy, copy_gone), (says, said)) = (kept(), channel());
        let _look = Look::start(Some(viewer), &at("a.txt"), None, Some(None), Box::new(copy), move |s| {
            let _ = says.send(s);
        })
        .unwrap();
        assert_eq!(said.recv_timeout(HANG_GUARD), Ok(Said::NotStarted));
        assert_eq!(copy_gone.recv_timeout(HANG_GUARD), Err(RecvTimeoutError::Disconnected), "kept for no Viewer");
    }
}

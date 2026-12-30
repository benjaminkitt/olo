//! D-Bus service files: what the bus starts for a name nobody has.

use std::{
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
};

/// How the first line of a file that a session wrote starts, before the
/// [`Session`]. (The buses skip a line that starts with `#`.)
const WRITTEN_BY: &str = "# Written by olo-session ";

/// A process among all others of this boot, by when it started (in the
/// kernel's ticks). An upgrade in place keeps both.
#[derive(Clone, Copy, PartialEq)]
struct Session {
    pid: u32,
    started: u64,
}

impl Session {
    /// The process `pid`, and its name.
    fn running(pid: u32) -> Result<(Session, String)> {
        let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
        let stat = String::from_utf8_lossy(&stat);
        if stat.rsplit_once(')').is_some_and(|(_, after)| matches!(after.split_whitespace().next(), Some("Z" | "X" | "x"))) {
            return Err(ErrorKind::NotFound.into());
        }
        // (`PID (NAME) STATE ...`, and the name may have brackets and spaces:
        // proc_pid_stat(5).)
        let said = || {
            let (named, after) = stat.rsplit_once(')')?;
            Some((Session { pid, started: after.split_whitespace().nth(19)?.parse().ok()? }, named.split_once('(')?.1.to_owned()))
        };
        said().ok_or_else(|| ErrorKind::InvalidData.into())
    }

    fn line(self) -> String {
        format!("{WRITTEN_BY}{} {}\n", self.pid, self.started)
    }

    /// The session whose [`Session::line`] `text` starts with, exactly, and
    /// the rest of it.
    fn first_in(text: &str) -> Option<(Session, &str)> {
        let (pid, started) = text.strip_prefix(WRITTEN_BY)?.split_once('\n')?.0.split_once(' ')?;
        let session = Session { pid: pid.parse().ok().filter(|pid| *pid > 0)?, started: started.parse().ok()? };
        Some((session, text.strip_prefix(&session.line())?))
    }

    /// Whether it isn't running any more. (No, where that can't be told.)
    fn ended(self) -> bool {
        match Session::running(self.pid) {
            Ok((now, name)) => now != self || name != "olo-session",
            Err(e) => e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH),
        }
    }
}

/// The same process identity that owns a bus service. A missing PID
/// has ended. Other errors leave its ownership undecided.
pub(crate) fn process(pid: u32) -> Result<Option<(u64, String)>> {
    match Session::running(pid) {
        Ok((session, name)) => Ok(Some((session.started, name))),
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        Err(e) => Err(e),
    }
}

/// A program of Olo's that the bus starts, with `args`, for `name`.
pub struct Service {
    pub name: &'static str,
    pub program: &'static str,
    pub args: &'static [&'static str],
}

impl Service {
    /// The file that has the bus start this program, installed in `bin`.
    ///
    /// The bus splits `Exec` into words as a shell does, so a path with a
    /// space or an apostrophe is quoted to stay one word. Some paths can't be
    /// written at all, and are an error. The two buses read a backslash in
    /// different ways: dbus-daemon takes one out before it reads the quotes,
    /// and dbus-broker doesn't.
    pub fn text(&self, bin: &Path) -> Result<String> {
        self.starting(&bin.join(self.program))
    }

    fn starting(&self, program: &Path) -> Result<String> {
        let Some(path) = program.to_str().filter(|p| !p.contains(['\n', '\r', '\\'])) else {
            let why = format!("{program:?} can't be written in a D-Bus service file: it has a backslash, a line break or bytes that aren't UTF-8");
            return Err(Error::new(ErrorKind::InvalidInput, why));
        };
        let mut exec = path.to_owned();
        if !path.chars().all(|c| c.is_alphanumeric() || "/._-+@:,=".contains(c)) {
            exec = format!("'{}'", path.replace('\'', r#"'"'"'"#));
        }
        for arg in self.args {
            exec = format!("{exec} {arg}");
        }
        Ok(format!("[D-BUS Service]\nName={}\nExec={exec}\n", self.name))
    }

    /// Where the file is while a session runs: the bus reads the runtime
    /// folder's services before all others, and they go with the login.
    pub fn path(&self, runtime: &Path) -> PathBuf {
        runtime.join(format!("dbus-1/services/{}.service", self.name))
    }

    /// The file this session writes there. It says which session wrote it,
    /// so one that ends does away with its own and never the next one's.
    fn ours(&self, bin: &Path) -> Result<String> {
        Ok(Session::running(std::process::id())?.0.line() + &self.text(bin)?)
    }

    /// The session that wrote `text` (None: one of a version that didn't say
    /// which), and the part that names the program (empty: that session has
    /// ended, [`Service::remove`]). None: it isn't a session's, but someone
    /// else's, even where it starts the same program.
    fn writer<'a>(&self, text: &'a str) -> Option<(Option<Session>, &'a str)> {
        let (by, service) = Session::first_in(text).map_or((None, text), |(by, service)| (Some(by), service));
        if by.is_some() && service.is_empty() {
            return Some((by, service));
        }
        let program = first_word(service)?;
        let program = Path::new(&program);
        let as_written = program.is_absolute() && program.file_name()? == self.program && self.starting(program).ok()? == service;
        as_written.then_some((by, service))
    }

    /// Whether a session wrote the file at `path`. (Looked at again if not:
    /// one that ends may have cut it down while it was read, once.)
    fn a_session_s(&self, path: &Path) -> bool {
        (0..2).any(|_| regular(path).is_some_and(|text| self.writer(&text).is_some()))
    }

    /// Has the bus start this program from now on, whatever it started
    /// before. Whether that changed the file.
    pub fn put(&self, runtime: &Path, bin: &Path) -> Result<bool> {
        let (path, text) = (self.path(runtime), self.ours(bin)?);
        if regular(&path).as_ref() == Some(&text) {
            return Ok(false);
        }
        crate::replace_file(&path, text.as_bytes())?;
        Ok(true)
    }

    /// [`Service::put`], where nobody but a session has a file for the name:
    /// another's is kept, and is an `AlreadyExists` error.
    pub fn add(&self, runtime: &Path, bin: &Path) -> Result<bool> {
        self.add_with(runtime, bin, || ())
    }

    /// (`looked` runs after each look at what is there, before the change it
    /// leads to: a test's way in. So does [`Service::remove_with`]'s.)
    fn add_with(&self, runtime: &Path, bin: &Path, mut looked: impl FnMut()) -> Result<bool> {
        let (path, text) = (self.path(runtime), self.ours(bin)?);
        if regular(&path).as_ref() == Some(&text) {
            return Ok(false);
        }
        let replaces = self.a_session_s(&path);
        looked();
        if !replaces {
            let written = crate::new_file(&path, text.as_bytes());
            // (Another session's may have come meanwhile.)
            if written.is_ok() || !self.a_session_s(&path) {
                return written.map(|()| true);
            }
        }
        // Written first and swapped in one step: the name always has a file,
        // the old one where the new one can't be written.
        let aside = crate::beside(&path, |aside| crate::new_file(aside, text.as_bytes()))?;
        let swapped = match crate::exchange(&aside, &path) {
            // (Its session, of a version that removes it, has just ended.)
            Err(e) if e.kind() == ErrorKind::NotFound => crate::rename_new(&aside, &path).map(|()| false),
            swapped => swapped.map(|()| true),
        };
        match swapped {
            Err(e) => {
                let _ = std::fs::remove_file(&aside);
                return Err(e);
            }
            Ok(false) => return Ok(true),
            Ok(true) if self.a_session_s(&aside) => {
                std::fs::remove_file(&aside)?;
                return Ok(true);
            }
            Ok(true) => looked(),
        }
        // Another program put its file there a moment ago: that goes back,
        // for this one.
        let swap_back = || crate::exchange(&aside, &path).map_err(|e| crate::kept(&aside, e));
        swap_back()?;
        if regular(&aside).as_ref() == Some(&text) {
            std::fs::remove_file(&aside)?;
            return Err(ErrorKind::AlreadyExists.into());
        }
        // A newer one had replaced this one already, and is the one to stay.
        swap_back()?;
        Err(crate::kept(&aside, ErrorKind::AlreadyExists.into()))
    }

    /// The session that named the program in `text`, where it says which.
    fn named_by(&self, text: &str) -> Option<Session> {
        self.writer(text).filter(|(_, service)| !service.is_empty())?.0
    }

    /// This session is ending. Its file still names the program, for another
    /// session that is the person's by now, and says that the one that wrote
    /// it has ended, so whichever of the two is there last can
    /// [`Service::remove`] it.
    pub fn leave(&self, runtime: &Path) -> Result<()> {
        use std::os::unix::fs::FileExt as _;
        let Some((file, text)) = crate::hold(&self.path(runtime))? else { return Ok(()) };
        let (this, _) = Session::running(std::process::id())?;
        if self.named_by(&text) != Some(this) {
            return Ok(());
        }
        // The line names a process that isn't running from now on, by the last
        // digit of when it started. (One byte: nobody reads half of it.)
        let line = this.line();
        let last = line.len() - 2;
        let another = b'0' + (line.as_bytes()[last] - b'0' + 1) % 10;
        file.to_write()?.write_all_at(&[another], last as u64)
    }

    /// The bus isn't to start this program any more, where the session that
    /// named it has ended ([`Service::leave`]). Whether that changed the file.
    ///
    /// The file is cut down to its first line. The bus skips it, and goes by
    /// what the next folder says for the name. It isn't removed: the next
    /// session's could be there by then ([`crate::Held::to_write`]).
    pub fn remove(&self, runtime: &Path) -> Result<bool> {
        self.remove_with(runtime, || ())
    }

    fn remove_with(&self, runtime: &Path, looked: impl FnOnce()) -> Result<bool> {
        let Some((file, text)) = crate::hold(&self.path(runtime))? else { return Ok(false) };
        looked();
        let Some(by) = self.named_by(&text).filter(|by| by.ended()) else { return Ok(false) };
        file.to_write()?.set_len(by.line().len() as u64)?;
        Ok(true)
    }
}

/// What the regular file at `path` says. (A link is someone else's.)
fn regular(path: &Path) -> Option<String> {
    Some(crate::hold(path).ok()??.1)
}

/// The file name of the program that a service file's `text` starts.
pub fn program(text: &str) -> Option<String> {
    Some(Path::new(&first_word(text)?).file_name()?.to_str()?.to_owned())
}

/// The first word of a service file's `Exec`.
fn first_word(text: &str) -> Option<String> {
    let (mut word, mut quote) = (String::new(), None);
    for c in text.lines().find_map(|l| l.trim().strip_prefix("Exec="))?.trim_start().chars() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() => break,
            _ => word.push(c),
        }
    }
    Some(word)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    const PROMPTS: Service = Service { name: "org.example.Prompts", program: "olo-prompts", args: &["--activated", "org.example.Prompts"] };

    /// The bus ran the wrong program, or none, where Olo's folder has one of
    /// these in its name.
    #[test]
    fn the_bus_is_given_the_program_s_path_or_nothing() {
        for (bin, exec) in
            [("/home/kim/.local/bin", "/home/kim/.local/bin/olo-prompts"), ("/opt/Kim's programs", r#"'/opt/Kim'"'"'s programs/olo-prompts'"#), ("/opt/50% $HOME", "'/opt/50% $HOME/olo-prompts'")]
        {
            assert_eq!(PROMPTS.text(Path::new(bin)).unwrap(), format!("[D-BUS Service]\nName=org.example.Prompts\nExec={exec} --activated org.example.Prompts\n"));
        }
        let scratch = crate::test_dir::new("dbus-service-");
        for bin in [&b"/opt/a\nExec=b"[..], b"/opt/a\rb", b"/opt/a\\b", b"/opt/\xff"] {
            let bin = Path::new(std::ffi::OsStr::from_bytes(bin));
            for named in [PROMPTS.put(scratch.path(), bin), PROMPTS.add(scratch.path(), bin)] {
                assert_eq!(named.unwrap_err().kind(), ErrorKind::InvalidInput, "{bin:?}");
            }
        }
        assert!(!PROMPTS.path(scratch.path()).exists());
    }

    const THEIRS: &str = "[D-BUS Service]\nName=org.example.Prompts\nExec=/usr/bin/other-prompts\n";

    /// Another session, which runs until its stdin is closed.
    fn next_session(scratch: &Path) -> std::process::Child {
        use std::{io::BufRead as _, os::unix::process::CommandExt as _, process::Stdio};
        let program = scratch.join("olo-session");
        std::os::unix::fs::symlink("/bin/sh", &program).unwrap();
        let mut next = std::process::Command::new(program).arg0("sh").args(["-c", "echo; read -r end"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        // (By then it has its name.)
        std::io::BufReader::new(next.stdout.take().unwrap()).read_line(&mut String::new()).unwrap();
        next
    }

    fn written_by(pid: u32, bin: &str) -> String {
        Session::running(pid).unwrap().0.line() + &PROMPTS.text(Path::new(bin)).unwrap()
    }

    /// Olo lost another program's file that came while Olo was changing its
    /// own. Another session's is replaced: of two that started at once, one
    /// had no file for the name.
    #[test]
    fn a_file_that_another_adds_meanwhile_stays() {
        let sessions = crate::test_dir::new("dbus-service-");
        let mut next = next_session(sessions.path());
        let next_s = written_by(next.id(), "/opt/new");
        let ours = written_by(std::process::id(), "/opt/new");
        for (there, comes, left) in [(None, THEIRS, THEIRS), (Some("/opt/old"), THEIRS, THEIRS), (None, &*next_s, &*ours)] {
            let scratch = crate::test_dir::new("dbus-service-");
            let run = scratch.path();
            let file = PROMPTS.path(run);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            if let Some(bin) = there {
                assert!(PROMPTS.add(run, Path::new(bin)).unwrap());
            }
            let mut comes = Some(comes);
            let added = PROMPTS.add_with(run, Path::new("/opt/new"), || {
                if let Some(text) = comes.take() {
                    crate::replace_file(&file, text.as_bytes()).unwrap();
                }
            });
            assert_eq!(std::fs::read_to_string(&file).unwrap(), left);
            assert_eq!(added.map_err(|e| e.kind()), if left == ours { Ok(true) } else { Err(ErrorKind::AlreadyExists) });
            assert_eq!(std::fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "something is left beside it");
        }
        drop(next.stdin.take());
        next.wait().unwrap();
    }

    /// One session's end took the next one's file, or hid it for as long as it
    /// looked whose it was: whoever asked then was given GTK's program.
    #[test]
    fn a_session_that_ends_hides_no_other_file() {
        let scratch = crate::test_dir::new("dbus-service-");
        let run = scratch.path();
        let mut next = next_session(run);
        let (ours, next_s) = (written_by(std::process::id(), "/opt/olo"), written_by(next.id(), "/opt/olo"));
        let first_line = |text: &str| text.split_inclusive('\n').next().unwrap().to_owned();
        let unsaid = PROMPTS.text(Path::new("/opt/olo")).unwrap();
        let file = PROMPTS.path(run);
        crate::replace_file(&file, b"").unwrap();
        // (Any name that comes or goes there changes the folder's own time.)
        let folder = std::fs::File::open(file.parent().unwrap()).unwrap();
        let long_ago = std::time::SystemTime::UNIX_EPOCH;
        let ends = |there: &str, comes: Option<&str>| {
            crate::replace_file(&file, there.as_bytes()).unwrap();
            folder.set_modified(long_ago).unwrap();
            PROMPTS.leave(run).unwrap();
            let changed = PROMPTS.remove_with(run, || {
                if let Some(text) = comes {
                    crate::replace_file(&file, text.as_bytes()).unwrap();
                    folder.set_modified(long_ago).unwrap();
                }
            });
            assert_eq!(folder.metadata().unwrap().modified().unwrap(), long_ago, "a name came or went");
            (changed.unwrap(), std::fs::read_to_string(&file).unwrap())
        };
        let (changed, left) = ends(&ours, None);
        assert!(changed && Session::first_in(&left).is_some_and(|(by, service)| by.pid == std::process::id() && service.is_empty()), "{left}");
        for comes in [&*next_s, THEIRS] {
            assert_eq!(ends(&ours, Some(comes)).1, comes);
        }
        // (The last: of a version that didn't say which session wrote it.)
        for there in [&*next_s, THEIRS, &unsaid] {
            assert_eq!(ends(there, None), (false, there.to_owned()));
        }
        drop(next.stdin.take());
        next.wait().unwrap();
        assert_eq!(ends(&next_s, None), (true, first_line(&next_s)));
        assert_eq!(ends(&first_line(&next_s), None), (false, first_line(&next_s)), "the bus is told once");
        assert!(PROMPTS.add(run, Path::new("/opt/olo")).unwrap(), "the next session names it again");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), ours);
    }

    /// A file whose first line is only like a session's was replaced, and
    /// lost.
    #[test]
    fn a_file_like_a_session_s_stays() {
        let scratch = crate::test_dir::new("dbus-service-");
        let service = PROMPTS.text(Path::new("/opt/olo")).unwrap();
        let mut others = vec![String::new(), format!("{WRITTEN_BY}7 8"), format!("{WRITTEN_BY}7 8\n{service}\n"), format!("{WRITTEN_BY}7 8\n{THEIRS}")];
        for by in ["", " ", "7", "7 ", " 7", "7  8", "7 8 ", "1 2 3", "07 8", "7 08", "+7 8", "0 8", "7 -8", "4294967296 8", "7 8\r", "7 x"] {
            others.extend([&*service, ""].map(|service| format!("{WRITTEN_BY}{by}\n{service}")));
        }
        let file = PROMPTS.path(scratch.path());
        for text in others {
            crate::replace_file(&file, text.as_bytes()).unwrap();
            let added = PROMPTS.add(scratch.path(), Path::new("/opt/new")).map_err(|e| e.kind());
            let removed = PROMPTS.remove(scratch.path()).map_err(|e| e.kind());
            assert_eq!((std::fs::read_to_string(&file).unwrap(), added, removed), (text, Err(ErrorKind::AlreadyExists), Ok(false)));
        }
    }

    /// The last session's file went as this one was about to replace it, and
    /// the name was left with none.
    #[test]
    fn a_file_that_goes_meanwhile_is_written_again() {
        let scratch = crate::test_dir::new("dbus-service-");
        let run = scratch.path();
        PROMPTS.add(run, Path::new("/opt/old")).unwrap();
        assert!(PROMPTS.add_with(run, Path::new("/opt/new"), || std::fs::remove_file(PROMPTS.path(run)).unwrap()).unwrap());
        assert_eq!(regular(&PROMPTS.path(run)), PROMPTS.ours(Path::new("/opt/new")).ok());
    }

    /// Two other programs' files in a row: the first was deleted, and so was
    /// whatever had the name it was moved to.
    #[test]
    fn someone_else_s_file_is_never_deleted() {
        let scratch = crate::test_dir::new("dbus-service-");
        let file = PROMPTS.path(scratch.path());
        PROMPTS.add(scratch.path(), Path::new("/opt/old")).unwrap();
        let mut come = ["first", "second"].into_iter();
        let newer = PROMPTS.add_with(scratch.path(), Path::new("/opt/new"), || crate::replace_file(&file, come.next().unwrap().as_bytes()).unwrap());
        let others = |but: &Path| std::fs::read_dir(but.parent().unwrap()).unwrap().map(|e| e.unwrap().path()).filter(|p| p != but).collect::<Vec<_>>();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        let [kept] = &others(&file)[..] else { panic!("{:?}", others(&file)) };
        assert_eq!(std::fs::read(kept).unwrap(), b"first");
        assert!(newer.unwrap_err().to_string().contains(&kept.display().to_string()));

        let mut taken = Vec::new();
        let aside = crate::beside(&file, |aside| {
            // (The first few names are in use.)
            if taken.len() < 3 {
                std::fs::write(aside, "in use").unwrap();
                taken.push(aside.to_owned());
            }
            crate::rename_new(&file, aside)
        });
        assert!(taken.iter().all(|t| std::fs::read(t).unwrap() == b"in use"));
        assert_eq!(std::fs::read(aside.unwrap()).unwrap(), b"second");
    }
}

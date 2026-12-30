//! The installed Antigravity program, held open, and the version it
//! reports. The file has no fixed place for its version: Go packs a
//! program's strings by length, so `1.5.30` sat beside a `LINUX`
//! string of its length and `1.6.1` sits elsewhere. The program is
//! asked instead, `--version`, through the descriptor held here, in
//! an empty home with nothing of the account's.
//!
//! `olo-armadad` can't be read by other processes (`PR_SET_DUMPABLE`
//! 0), its own children among them: none can open
//! `/proc/DAEMON/fd/N`. The child that asks keeps the descriptor and
//! runs the file as `/proc/self/fd/N`, in its own table. The usage
//! check's child does the same on its terminal (`spawn`).
use super::{Cancel, Failure, Result};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// How long `--version` may take before it is ended. agy 1.6.1 answers
/// in half a second. This ends only a program that hangs.
const VERSION_HANG_GUARD: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp(u64, u64, u64, i64, i64, i64, i64);

fn stamp(m: fs::Metadata) -> Stamp {
    Stamp(m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
}

/// Where a program is asked its version: the account's home, for its
/// `PATH`, and a folder of the daemon's for the empty home it runs in.
pub(super) struct Ask<'a> {
    pub home: &'a Path,
    pub scratch: PathBuf,
}

pub(super) struct Installed {
    pub(super) path: PathBuf,
    stamp: Stamp,
    file: File,
    pub version: Option<[u32; 3]>,
}

impl Installed {
    pub fn read(path: &Path, ask: &Ask, stop: &Cancel) -> Result<Self> {
        let open = || {
            let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
            // Starting the version probe replaces descriptors 0, 1 and
            // 2. Keep the program out of those slots even in a daemon
            // started with one of its streams closed.
            let file = if file.as_raw_fd() <= libc::STDERR_FILENO {
                use std::os::fd::FromRawFd as _;
                // SAFETY: file stays open and owns the original descriptor.
                let copy = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
                if copy < 0 {
                    return None;
                }
                // SAFETY: fcntl returned a new descriptor for this file.
                unsafe { File::from_raw_fd(copy) }
            } else {
                file
            };
            let meta = file.metadata().ok()?;
            (path.is_absolute() && meta.is_file()).then_some((file, meta))
        };
        let (file, meta) = open().ok_or(Failure::Version)?;
        let mut program = Self { path: path.to_owned(), stamp: stamp(meta), file, version: None };
        program.version = program.ask(ask, stop)?;
        if !program.current() { return Err(Failure::Changed) }
        Ok(program)
    }

    pub fn matches(&self, path: &Path) -> bool {
        self.path == path && self.current()
    }

    pub fn current(&self) -> bool {
        fs::metadata(&self.path).is_ok_and(|m| stamp(m) == self.stamp)
    }

    /// The held file run on a terminal, in place of `cfg.argv[0]`. The
    /// child runs a duplicate of the descriptor from its own table
    /// (`SpawnedPty::spawn_held`) and keeps nothing else of the daemon's.
    pub fn spawn(&self, cfg: &olo_armada_pty::PtySpawnConfig) -> std::result::Result<olo_armada_pty::SpawnedPty, olo_armada_pty::PtyError> {
        olo_armada_pty::SpawnedPty::spawn_held(cfg, self.file.as_fd())
    }

    /// The version the held file reports. `None` when it did not answer
    /// with one line `N.N.N` and exit 0 inside the guard.
    fn ask(&self, ask: &Ask, stop: &Cancel) -> Result<Option<[u32; 3]>> {
        static ASKS: AtomicU64 = AtomicU64::new(0);
        stop.wait(None)?;
        // A home for this ask alone, so two at once each have theirs.
        let root = ask.scratch.join(format!("agy-version-{}-{}", std::process::id(), ASKS.fetch_add(1, Ordering::Relaxed)));
        let root = root.as_path();
        // (One a daemon before this left under the same number.)
        let _ = fs::remove_dir_all(root);
        if fs::create_dir_all(&ask.scratch).is_err() || DirBuilder::new().mode(0o700).create(root).is_err() {
            return Ok(None);
        }
        let held = self.file.as_raw_fd();
        let mut command = olo_armada_proto::fds::command(format!("/proc/self/fd/{held}"));
        // A script's interpreter reopens the program after exec. The
        // probe also needs its three streams. When /dev/null opened as
        // stdin, dup2(0, 0) left its close-on-exec flag set.
        // SAFETY: fcntl alone between fork and exec, after the marking
        // `fds::command` does there.
        unsafe {
            command.pre_exec(move || {
                for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO, held] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        command
            .arg("--version")
            .env_clear()
            .env("HOME", root)
            .env("PATH", crate::account_path::path(ask.home, Some(&self.path), None))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
            .env("BROWSER", "/bin/false")
            .env("DISABLE_AUTOUPDATER", "1")
            .env("TERM", "dumb")
            .current_dir(root);
        for (name, folder) in [("XDG_CONFIG_HOME", ".config"), ("XDG_CACHE_HOME", ".cache"), ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state"), ("TMPDIR", "tmp")] {
            command.env(name, root.join(folder));
        }
        // (One byte more than the longest version taken: a full buffer is refused.)
        let mut said = [0; 64];
        let answer = crate::probe::cancellable(&mut command, &mut said, VERSION_HANG_GUARD, stop);
        let _ = fs::remove_dir_all(root);
        // (The probe gives nothing for a cancel too.)
        stop.wait(None)?;
        Ok(answer.filter(|(status, _)| status.success()).and_then(|(_, n)| parse(said[..n].strip_suffix(b"\n")?)))
    }
}

fn parse(bytes: &[u8]) -> Option<[u32; 3]> {
    let mut fields = std::str::from_utf8(bytes).ok()?.split('.');
    let mut version = [0; 3];
    for number in &mut version {
        let part = fields.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    fields.next().is_none().then_some(version)
}

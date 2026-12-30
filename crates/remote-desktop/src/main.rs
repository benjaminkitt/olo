//! `olo-remote-desktop`: Remote Desktop, the person's own RDP server
//! (issue #152). One of the session's shell services: asleep while
//! Remote Desktop is off, and answering on the ticked networks' own
//! addresses while it's on.
//!
//! ```text
//! olo-remote-desktop                  the service
//! olo-remote-desktop --before-sign-in the service, as the person's unit
//! olo-remote-desktop --status [--json]
//! olo-remote-desktop --disconnect     let the connected device go
//! olo-remote-desktop --off            turn Remote Desktop off
//! olo-remote-desktop --restore-sound  put sound back if a crash left it
//! ```
//!
//! Nothing here turns Remote Desktop on, adds a network or shows the
//! password: only Preferences does, for the person at the computer.

mod cert;
mod clipboard;
mod desktop;
mod display;
mod input;
mod limits;
mod net;
mod notices;
mod secret;
mod server;
mod service;
mod session;
mod sound;
mod tailscale;
#[cfg(test)]
mod tests;

use std::{
    fs::File,
    io::{self, Read as _},
    path::{Path, PathBuf},
    process::ExitCode,
};

use olo_protocol::remote_desktop::{CantStart, Recent, Refusal, Settings, State, Status};
use tokio::sync::mpsc;

use crate::service::{Exit, Mode, Wake};

const USAGE: &str = "usage: olo-remote-desktop [--before-sign-in | --status [--json] | --disconnect | --off | --restore-sound]";

fn main() -> ExitCode {
    olo_crash::install();
    // (`args()` panics on any argument that isn't UTF-8, and that includes
    // the program's own path when its install folder's name isn't UTF-8.
    // An option that isn't UTF-8 matches none here and gets the usage.)
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let done = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => return run(Mode::Session),
        ["--before-sign-in"] => return run(Mode::Unit),
        ["--status"] => {
            // (Its times on Olo's clock, as the service's notices are.)
            follow_language();
            status(false)
        }
        ["--status", "--json"] => status(true),
        ["--disconnect"] => disconnect(),
        ["--off"] => off(),
        ["--restore-sound"] => sound::restore(),
        ["--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["--version"] => {
            println!("olo-remote-desktop {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err(USAGE.to_owned()),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("olo-remote-desktop: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What the service says it is doing (design 6.7): on or off and why,
/// the addresses it answers on, whether it answers before sign-in, the
/// device connected and since when, and the recent connections.
fn status(json: bool) -> Result<(), String> {
    let state = State::load();
    // (The unit's state, while it serves: it runs as
    // `olo-remote-desktop.service`, the session's copy in the session.)
    let by_unit = i32::try_from(state.pid).is_ok_and(|pid| pid > 0 && olo_system::systemd::user_unit_of(pid).as_deref() == Some(olo_protocol::remote_desktop::UNIT));
    print!("{}", report(&Settings::load(), &state, &Recent::load(), by_unit, json)?);
    Ok(())
}

/// [`status`]'s words, for `settings`, the `state` published (`by_unit`:
/// the unit's) and `recent`: as JSON or as lines.
fn report(settings: &Settings, state: &State, recent: &Recent, by_unit: bool, json: bool) -> Result<String, String> {
    use std::fmt::Write as _;
    // (Only the unit answers before sign-in, and only while it listens.)
    let answers_before_sign_in = by_unit && state.status == Status::Listening;
    if json {
        let report = serde_json::json!({
            "on": settings.enabled,
            "before_sign_in": settings.before_sign_in,
            "answers_before_sign_in": answers_before_sign_in,
            "state": state,
            "recent": recent.connections,
        });
        return serde_json::to_string_pretty(&report).map(|r| r + "\n").map_err(|e| e.to_string());
    }
    let mut out = String::new();
    let said = match &state.status {
        Status::Off => "Off. Nothing is listening.".to_owned(),
        Status::NoNetwork => "On, but no network is ticked in Listen On.".to_owned(),
        Status::Waiting { network } => format!("On, waiting for {}.", net::label(network)),
        Status::Listening => "On, listening.".to_owned(),
        Status::CantListen { address, .. } => format!("On, but {address} can't be listened on."),
        // (The unit reads the password from the file the session's copy
        // wrote for it, never from the keyring.)
        Status::CantStart { why: CantStart::Password } if by_unit => "On, but its password for before sign-in can't be read.".to_owned(),
        Status::CantStart { why: CantStart::Password } => "On, but its password can't be read from the keyring.".to_owned(),
        Status::CantStart { why: CantStart::Certificate } => "On, but its certificate can't be read.".to_owned(),
        Status::Unavailable => "Remote Desktop isn't available on this screen.".to_owned(),
    };
    let _ = writeln!(out, "Remote Desktop: {said}");
    for l in &state.listening {
        let _ = writeln!(out, "  {}: {}", net::label(&l.network), l.address);
    }
    let before = if answers_before_sign_in {
        "answers"
    } else if settings.before_sign_in && state.before_sign_in_failed {
        "doesn't answer, because its service isn't running (olo-remote-desktop.service)"
    } else {
        "doesn't answer"
    };
    let _ = writeln!(out, "Before sign-in: {before}");
    let when = |secs: u64| olo_kit_base::clock::full(i64::try_from(secs).unwrap_or(i64::MAX), olo_kit_base::clock::twenty_four_hour());
    match &state.connected {
        Some(c) => _ = writeln!(out, "Connected: {} ({}, over {}) since {}", c.name, c.address, net::label(&c.network), when(c.since)),
        None => _ = writeln!(out, "Connected: no device"),
    }
    if !recent.connections.is_empty() {
        let _ = writeln!(out, "Recent connections:");
    }
    for c in recent.connections.iter().rev().take(10) {
        let what = match (&c.refused, c.ended) {
            (Some(Refusal::WrongPasswords), _) => "refused after five wrong passwords".to_owned(),
            (Some(Refusal::SomeoneSignedIn), _) => "refused: someone else is signed in".to_owned(),
            (None, _) if c.turned_away => "passed the password and was turned away".to_owned(),
            (None, _) if c.failed == 1 => "1 wrong password".to_owned(),
            (None, _) if c.failed > 1 => format!("{} wrong passwords", c.failed),
            (None, Some(ended)) if c.did_not_sign_in => format!("did not sign in, ended {}", when(ended)),
            (None, Some(ended)) => format!("ended {}", when(ended)),
            (None, None) if state.connected.as_ref().is_some_and(|d| if c.id != 0 { d.id == c.id } else { d.since == c.at && d.address == c.address }) => "connected now".to_owned(),
            (None, None) => "ended when the service stopped".to_owned(),
        };
        let from = if c.from == c.address { c.address.clone() } else { format!("{} ({})", c.from, c.address) };
        let _ = writeln!(out, "  {}  {from} over {}: {what}", when(c.at), net::label(&c.network));
    }
    Ok(out)
}

/// The service's process, if it's this user's `olo-remote-desktop`.
fn service_pid() -> Option<i32> {
    let state = State::load();
    let pid = i32::try_from(state.pid).ok().filter(|p| *p > 0)?;
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let name = exe.file_name()?.to_string_lossy().into_owned();
    let ours = name.trim_end_matches(" (deleted)") == olo_protocol::remote_desktop::PROGRAM;
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: getuid has no failure.
    let mine = std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == unsafe { libc::getuid() });
    (ours && mine).then_some(pid)
}

fn disconnect() -> Result<(), String> {
    if State::load().connected.is_none() {
        println!("No device is connected.");
        return Ok(());
    }
    let pid = service_pid().ok_or("Remote Desktop's service isn't running")?;
    // SAFETY: a signal to our own service.
    if unsafe { libc::kill(pid, libc::SIGUSR1) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Turn Remote Desktop off: the service sees its settings change, lets
/// the device go and stops listening. (Settings that can't be read are
/// left alone: written again from nothing, they would lose the rest.)
fn off() -> Result<(), String> {
    let path = Settings::path();
    let mut settings = Settings::read_from(&path).map_err(|e| format!("{}: {e}; Remote Desktop wasn't turned off", path.display()))?;
    if settings.enabled {
        settings.enabled = false;
        settings.save().map_err(|e| format!("{}: {e}", Settings::path().display()))?;
    }
    println!("Remote Desktop is off.");
    Ok(())
}

/// The service, until SIGTERM (or, as the unit, until it isn't wanted).
/// How long the service waits, as it ends, for its connections to give
/// the sound back.
const SOUND_BACK_GUARD: std::time::Duration = std::time::Duration::from_secs(10);

fn run(mode: Mode) -> ExitCode {
    // Not on an Agent Screen: its app_server offers no Remote Desktop.
    if olo_xdg::screen().is_some() {
        return ExitCode::from(olo_xdg::SERVICE_NOT_WANTED as u8);
    }
    // One copy of each at a time: a second would put back the sound the
    // first holds, and write over its state.
    let _instance = match instance(mode) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("olo-remote-desktop: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Keep the default stop action while waiting for another copy.
    // Block stops before starting any threads. They inherit that mask.
    let stops = match Stops::listen() {
        Ok(stops) => stops,
        Err(e) => {
            eprintln!("olo-remote-desktop: can't listen for a stop: {e}");
            return ExitCode::FAILURE;
        }
    };
    // (A crash left sound with Remote Desktop: put it back. Not while
    // another copy holds it for a device.)
    if let Err(e) = sound::restore() {
        eprintln!("olo-remote-desktop: sound couldn't be put back: {e}");
    }
    follow_language();
    // (The program's file, which an upgrade replaces and the new version
    // starts from.)
    let program = program_file();
    let followed = program.as_ref().ok().cloned();
    let (wake_tx, wake) = mpsc::unbounded_channel();
    watch(&wake_tx, mode, followed.as_deref());
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("olo-remote-desktop: {e}");
            return ExitCode::FAILURE;
        }
    };
    let local = tokio::task::LocalSet::new();
    let exit = local.block_on(&runtime, async {
        signals(wake_tx.clone(), followed);
        let service = service::Service::run(service::World::real(mode), wake);
        tokio::pin!(service);
        tokio::select! {
            exit = &mut service => Ok(exit),
            stopped = stops.wait() => {
                let _ = wake_tx.send(Wake::Stop);
                service.await;
                stopped.map(|()| Exit::Stopped)
            }
        }
    });
    // (Their handlers gone, the connections' sound threads put the sound
    // back: the process doesn't end with the computer's speakers silent.)
    drop(local);
    drop(runtime);
    sound::settle(SOUND_BACK_GUARD);
    let upgrade = exit.and_then(|exit| if exit == Exit::Upgrade { stops.may_upgrade() } else { Ok(false) });
    if let Err(e) = upgrade {
        eprintln!("olo-remote-desktop: can't check for a stop: {e}");
        return ExitCode::FAILURE;
    }
    if matches!(upgrade, Ok(true)) {
        // The program's new file, in this process: systemd (the unit) or
        // olo-session (the session's copy) still follows it, and nothing
        // runs after it stops (`ExecStopPost`).
        let exe = match program {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!("olo-remote-desktop: the new program can't be found: {e}");
                return ExitCode::FAILURE;
            }
        };
        eprintln!("olo-remote-desktop: upgraded: starting again as the new version");
        let mut new = std::process::Command::new(&exe);
        if mode == Mode::Unit {
            new.arg("--before-sign-in");
        }
        // (`exec_self` keeps SIGPIPE ignored. `Command::exec` sets it back
        // to its default for the whole process before it tries, so a
        // write to a closed pipe on a thread still running, such as the
        // one following NetworkManager, would end the service.)
        let e = olo_xdg::exec_self(&new);
        // (systemd or olo-session starts it again, as the new file.)
        eprintln!("olo-remote-desktop: {} can't be started: {e}", exe.display());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// This mode's lock, held while the process lives (closed as it ends or
/// starts another program). Waits for a copy still running to end.
fn instance(mode: Mode) -> Result<std::fs::File, String> {
    use std::os::unix::{fs::OpenOptionsExt as _, io::AsRawFd as _};
    let name = match mode {
        Mode::Session => "olo-remote-desktop.lock",
        Mode::Unit => "olo-remote-desktop-unit.lock",
    };
    let path = olo_xdg::runtime_dir().join(name);
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: flock on a descriptor we hold.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(file);
    }
    eprintln!("olo-remote-desktop: another copy is running; this one starts once it ends");
    loop {
        // SAFETY: as above, waiting.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("{}: {e}", path.display()));
        }
    }
}

/// Where app_server keeps the settings the service shares: the language
/// and the clock.
fn app_server_settings() -> PathBuf {
    olo_xdg::config_dir().join("app_server.json")
}

/// The language and the clock's hours, as Olo's settings say (notices
/// and `--status` follow them).
fn follow_language() {
    let settings = std::fs::read(app_server_settings()).ok().and_then(|b| serde_json::from_slice::<olo_protocol::Settings>(&b).ok());
    olo_kit_base::words::start(settings.as_ref().map_or("", |s| s.language.as_str()));
    if let Some(s) = settings {
        olo_kit_base::clock::set_twenty_four_hour(s.clock.twenty_four_hour);
    }
}

/// What wakes the service from outside. Files (each followed itself, not
/// its folder, which changes for many other reasons): its settings, the
/// keyring's lock, a new password, who may answer before sign-in, the
/// lock screen's wrong passwords, the person's coming back, the language;
/// the unit also its password's file and its own program, and the
/// session's copy the state file (the unit's, while it serves). Besides:
/// addresses and links (the kernel) and the Wi-Fi networks joined
/// (NetworkManager). Files the kernel's queue overflowed for are all
/// reported, so nothing is missed.
fn watch(wake: &mpsc::UnboundedSender<Wake>, mode: Mode, program: Option<&Path>) {
    use olo_protocol::remote_desktop as rd;
    let settings = Settings::path();
    let keyring = olo_xdg::runtime_dir().join("olo-secrets.json");
    let state = State::path();
    let (lock_wrong, seen) = (rd::lock_wrong_path(), rd::seen_path());
    let enrolled = olo_greet::remote::enrolled_path(Path::new("/"));
    let language = app_server_settings();
    let password = match mode {
        Mode::Session => rd::new_password_path(),
        Mode::Unit => rd::nla_path(),
    };
    if mode == Mode::Unit
        && let Some(program) = program
    {
        watch_program(program.to_owned(), wake.clone());
    }
    let paths = vec![settings.clone(), keyring.clone(), state.clone(), lock_wrong.clone(), seen.clone(), enrolled.clone(), language.clone(), password.clone()];
    let tx = wake.clone();
    let watched = olo_watch::watch(paths, move |changed| {
        let has = |p: &PathBuf| changed.contains(p);
        let send = |w| {
            let _ = tx.send(w);
        };
        if has(&settings) {
            send(Wake::Settings);
        }
        if has(&keyring) {
            send(Wake::Keyring);
        }
        if has(&password) {
            send(Wake::NewPassword);
        }
        if has(&enrolled) {
            send(Wake::Enrolled);
        }
        if has(&state) && mode == Mode::Session {
            send(Wake::Unit);
        }
        if has(&lock_wrong) {
            send(Wake::WrongAtLockScreen);
        }
        if has(&seen) {
            send(Wake::Seen);
        }
        if has(&language) {
            follow_language();
        }
    });
    match watched {
        // (Kept for the service's life.)
        Some(w) => std::mem::forget(w),
        None => eprintln!("olo-remote-desktop: files can't be followed (inotify): changes to the settings are seen at the next start"),
    }
    let tx = wake.clone();
    olo_net::on_change(move || {
        let _ = tx.send(Wake::Network);
    });
    let tx = wake.clone();
    let started = std::thread::Builder::new().name("rd-links".into()).spawn(move || {
        // (Only the networks joined: a signal's strength or a link's rate
        // changes every few seconds and matters to nothing here.)
        let last: std::sync::Mutex<Option<Vec<(String, String)>>> = std::sync::Mutex::new(None);
        let tx_links = tx.clone();
        let on_links = move |links: olo_system::network::Links| {
            let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_ref() != Some(&links.joined) {
                *last = Some(links.joined.clone());
                let _ = tx_links.send(Wake::Wifi(links.joined));
            }
        };
        let mut told = false;
        let failed = |e: &olo_system::Error| {
            if !told {
                eprintln!("olo-remote-desktop: NetworkManager can't be followed yet (Wi-Fi networks aren't known by name until it is): {e}");
                told = true;
            }
        };
        // (Until NetworkManager is on the bus, then again a few times while
        // it fails, then once it starts again.)
        if let Err(e) = olo_system::network::follow_links(on_links, std::thread::sleep, failed) {
            eprintln!("olo-remote-desktop: NetworkManager can't be waited for: {e}");
        }
    });
    if let Err(e) = started {
        eprintln!("olo-remote-desktop: Wi-Fi networks can't be followed: {e}");
    }
}

/// The unit: its program's file `exe` followed, and [`Wake::Upgrade`]
/// told once it is another than the one running. (An upgrade before the
/// watch began is found by [`signals`].)
fn watch_program(exe: PathBuf, wake: mpsc::UnboundedSender<Wake>) {
    let watched = exe.clone();
    let watch = olo_watch::watch([exe.clone()], move |changed| {
        // (A file that can't be looked at yet is looked at again at its
        // next change.)
        if changed.contains(&watched) && replaced(&watched) == Some(true) {
            let _ = wake.send(Wake::Upgrade);
        }
    });
    match watch {
        // (Kept for the service's life.)
        Some(w) => std::mem::forget(w),
        None => eprintln!("olo-remote-desktop: {} can't be followed (inotify): an upgrade is seen at the next start", exe.display()),
    }
}

/// This program's file as installed: `/proc/self/exe`, less the
/// " (deleted)" the kernel adds to it once an upgrade has replaced the
/// file (taken off once, and not from a file of that name that is the
/// one running). Kept as bytes, so an install folder whose name isn't
/// UTF-8 stays as it is.
fn program_file() -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    let exe = std::env::current_exe()?;
    let path = exe.as_os_str().as_bytes();
    match path.strip_suffix(b" (deleted)") {
        Some(installed) if replaced(&exe) != Some(false) => Ok(PathBuf::from(std::ffi::OsString::from_vec(installed.to_vec()))),
        _ => Ok(exe),
    }
}

/// Whether the program's file at `path` is another than the one running
/// (an upgrade renamed a new one into place). None while either can't be
/// looked at.
fn replaced(path: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let (now, running) = (std::fs::metadata(path).ok()?, std::fs::metadata("/proc/self/exe").ok()?);
    Some((now.dev(), now.ino()) != (running.dev(), running.ino()))
}

/// A single reader owns SIGTERM and SIGINT until exec. A handler on
/// a worker thread could receive the signal but lose the chance to
/// record it when the main thread starts the new program.
struct Stops {
    file: File,
    set: libc::sigset_t,
}

impl Stops {
    fn listen() -> io::Result<Self> {
        use std::os::fd::FromRawFd as _;

        // SAFETY: block these two signals before any worker starts.
        // File takes sole ownership of the new descriptor.
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for signal in [libc::SIGTERM, libc::SIGINT] {
                libc::sigaddset(&mut set, signal);
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            let err = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            if err != 0 {
                return Err(io::Error::from_raw_os_error(err));
            }
            let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { file: File::from_raw_fd(fd), set })
        }
    }

    fn read(&self) -> io::Result<()> {
        (&self.file).read_exact(&mut [0; size_of::<libc::signalfd_siginfo>()])
    }

    async fn wait(&self) -> io::Result<()> {
        use std::os::fd::AsFd as _;
        use tokio::io::{Interest, unix::AsyncFd};

        // SAFETY: the borrowed file stays open until registration ends.
        let fd = unsafe { AsyncFd::register_with_interest(self.file.as_fd(), Interest::READABLE) }?;
        fd.async_io(Interest::READABLE, |_| self.read()).await
    }

    fn may_upgrade(&self) -> io::Result<bool> {
        // A stop during shutdown or sound restoration is still pending
        // on this descriptor. A later one ends the process by default,
        // including across exec and while the new copy waits for its lock.
        match self.read() {
            Ok(()) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        // SAFETY: unblock only the two signals we blocked on this thread.
        let err = unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &self.set, std::ptr::null_mut()) };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
        Ok(true)
    }
}

/// SIGUSR1: `--disconnect`. SIGURG:
/// olo-session says that `program`, this program's file, was replaced
/// (an upgrade). A SIGURG is passed over only while the file is the one
/// running: one that reaches the unit just after it became the new
/// version by itself doesn't start it again. (Where the file can't be
/// looked at, now or since the start, the copy takes olo-session's word
/// for it.) Then the file is looked at once, since an upgrade that came
/// before these listeners, while the process waited for its lock or put
/// the sound back, sent SIGURGs that nothing heard.
fn signals(wake: mpsc::UnboundedSender<Wake>, program: Option<PathBuf>) {
    use tokio::signal::unix::{SignalKind, signal};
    for raw in [libc::SIGUSR1, libc::SIGURG] {
        let Ok(mut s) = signal(SignalKind::from_raw(raw)) else { continue };
        let (tx, program) = (wake.clone(), program.clone());
        tokio::task::spawn_local(async move {
            while s.recv().await.is_some() {
                if raw == libc::SIGURG && program.as_deref().and_then(replaced) == Some(false) {
                    eprintln!("olo-remote-desktop: asked to upgrade, but this is the new version already");
                    continue;
                }
                let _ = tx.send(if raw == libc::SIGURG { Wake::Upgrade } else { Wake::Disconnect });
            }
        });
    }
    if program.as_deref().and_then(replaced) == Some(true) {
        let _ = wake.send(Wake::Upgrade);
    }
}

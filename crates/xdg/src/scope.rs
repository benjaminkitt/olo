//! Programs Olo starts, each in a systemd scope of its own named for it,
//! `app-olo-<app id>-<pid>.scope` (systemd's convention for desktops,
//! <https://systemd.io/DESKTOP_ENVIRONMENTS/>), so the portals can tell
//! which program is asking: xdg-desktop-portal reads an unsandboxed
//! program's app id from its unit's name (the desktop entry's id), for
//! screen sharing, Inhibit, GlobalShortcuts and notifications. Asked of
//! the person's systemd over D-Bus (`StartTransientUnit`, with the
//! process's pid) just after it starts, on a thread of its own; where
//! there is no systemd (a test session's bus) it stays where it was.
//! Chromium and Electron programs move themselves into a scope of their
//! own (`app-com.google.Chrome-….scope`) as they start, which wins.
//! Olo's own programs aren't put in one: they belong to the session.

#[cfg(target_os = "linux")]
use std::{convert::Infallible, sync::mpsc, time::Duration};

#[cfg(target_os = "linux")]
use zbus::zvariant::Value;

/// How long systemd has to answer.
#[cfg(target_os = "linux")]
const PATIENCE: Duration = Duration::from_secs(2);

/// `s` as part of a unit name: systemd's escaping, where `-` would
/// otherwise split it (`google-chrome` is `google\x2dchrome`).
fn escape(s: &str) -> String {
    let mut out = String::new();
    for (i, b) in s.bytes().enumerate() {
        if b.is_ascii_alphanumeric() || b == b':' || b == b'_' || (b == b'.' && i > 0) {
            out.push(b as char);
        } else {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// The scope's name for `app_id`'s process `pid`.
pub fn unit_name(app_id: &str, pid: u32) -> String {
    format!("app-olo-{}-{pid}.scope", escape(app_id))
}

/// Whether `program` (a command's first word) is one of Olo's own.
pub fn ours(program: &std::ffi::OsStr) -> bool {
    std::path::Path::new(program).file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b"olo-"))
}

/// Scope requests that a command should let finish before it exits.
/// Opening a target starts its request immediately, even in a batch.
#[derive(Default)]
pub struct Pending {
    #[cfg(target_os = "linux")]
    active: Option<(mpsc::Sender<Infallible>, mpsc::Receiver<Infallible>)>,
}

impl Pending {
    /// Wait only on the command thread. Closing the last sender ends the
    /// wait. One deadline covers every target and connection setup.
    pub fn finish(self) {
        #[cfg(target_os = "linux")]
        if let Some((sender, finished)) = self.active {
            drop(sender);
            let _ = finished.recv_timeout(PATIENCE);
        }
    }
}

/// Put process `pid`, just started for desktop entry `app_id`, in a
/// scope of its own (in the background: systemd's answer isn't waited
/// for).
#[cfg(target_os = "linux")]
pub fn place(pid: u32, app_id: &str) {
    if app_id.is_empty() {
        return;
    }
    let name = unit_name(app_id, pid);
    let _ = std::thread::Builder::new().name("app-scope".into()).spawn(move || {
        let started = session().and_then(|bus| start(&bus, &name, pid));
        match started {
            Ok(()) => tracing::debug!("started {name}"),
            Err(e) => tracing::debug!("{name}: {e}"),
        }
    });
}

#[cfg(not(target_os = "linux"))]
pub fn place(_pid: u32, _app_id: &str) {}

#[cfg(target_os = "linux")]
fn session() -> zbus::Result<zbus::blocking::Connection> {
    session_builder()?.method_timeout(PATIENCE).build()
}

#[cfg(target_os = "linux")]
pub(crate) fn place_child(child: std::process::Child, app_id: &str, pending: Option<&mut Pending>) {
    submit(child, app_id, pending, session);
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn place_child(child: std::process::Child, _app_id: &str, _pending: Option<&mut Pending>) {
    crate::reap_child(child);
}

#[cfg(target_os = "linux")]
fn submit(child: std::process::Child, app_id: &str, pending: Option<&mut Pending>, connect: impl FnOnce() -> zbus::Result<zbus::blocking::Connection> + Send + 'static) {
    let pid = child.id();
    let name = unit_name(app_id, pid);
    let active = pending.map(|p| p.active.get_or_insert_with(mpsc::channel).0.clone());
    // Keep ownership here until a worker can accept the child.
    let (send, take) = mpsc::channel::<std::process::Child>();
    let worker = std::thread::Builder::new().name("app-scope".into()).spawn(move || {
        let Ok(mut child) = take.recv() else { return };
        let result = connect().and_then(|bus| {
            // A handler can exit while connecting. Leave a live child
            // unreaped through the request so its PID cannot be reused.
            if !matches!(child.try_wait(), Ok(None)) {
                return Ok(());
            }
            start(&bus, &name, pid)?;
            tracing::debug!("started {name}");
            Ok(())
        });
        drop(active);
        if let Err(e) = result {
            tracing::debug!("{name}: {e}");
        }
        let _ = child.wait();
    });
    if let Err(e) = worker {
        tracing::debug!("could not start a scope worker: {e}");
        crate::reap_child(child);
    } else if let Err(mpsc::SendError(child)) = send.send(child) {
        crate::reap_child(child);
    }
}

/// Move `pids` into a transient systemd user scope named `name` (must
/// end in `.scope`), waiting up to [`PATIENCE`] for systemd's answer.
/// With `oom_continue`, sets `OOMPolicy=continue` so an OOM kill of one
/// process in the scope does not stop the rest.
#[cfg(target_os = "linux")]
pub fn move_pids(name: &str, pids: &[u32], description: &str, oom_continue: bool) -> zbus::Result<()> {
    if pids.is_empty() {
        return Ok(());
    }
    let bus = session()?;
    start_with(&bus, name, pids, description, oom_continue)
}

#[cfg(not(target_os = "linux"))]
pub fn move_pids(_name: &str, _pids: &[u32], _description: &str, _oom_continue: bool) -> Result<(), String> {
    Ok(())
}

/// Session bus builder, falling back to `/run/user/$UID/bus` when the
/// service environment lacks both `DBUS_SESSION_BUS_ADDRESS` and
/// `XDG_RUNTIME_DIR`.
#[cfg(target_os = "linux")]
fn session_builder() -> zbus::Result<zbus::blocking::connection::Builder<'static>> {
    zbus::blocking::connection::Builder::session().or_else(|e| {
        // SAFETY: getuid has no failure mode.
        let path = format!("/run/user/{}/bus", unsafe { libc::getuid() });
        if std::path::Path::new(&path).exists() {
            let addr = format!("unix:path={path}");
            zbus::blocking::connection::Builder::address(addr.as_str())
        } else {
            Err(e)
        }
    })
}

/// Ask systemd's manager on `bus` for scope `name` holding `pid`.
#[cfg(target_os = "linux")]
fn start(bus: &zbus::blocking::Connection, name: &str, pid: u32) -> zbus::Result<()> {
    start_with(bus, name, &[pid], "Application started by Olo", false)
}

/// Ask systemd's manager on `bus` for scope `name` holding `pids`.
#[cfg(target_os = "linux")]
fn start_with(bus: &zbus::blocking::Connection, name: &str, pids: &[u32], description: &str, oom_continue: bool) -> zbus::Result<()> {
    let mut properties: Vec<(&str, Value)> = vec![("PIDs", Value::from(pids.to_vec())), ("CollectMode", Value::from("inactive-or-failed")), ("Description", Value::from(description))];
    if oom_continue {
        properties.push(("OOMPolicy", Value::from("continue")));
    }
    let aux: Vec<(&str, Vec<(&str, Value)>)> = Vec::new();
    bus.call_method(Some("org.freedesktop.systemd1"), "/org/freedesktop/systemd1", Some("org.freedesktop.systemd1.Manager"), "StartTransientUnit", &(name, "fail", properties, aux))?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The app id xdg-desktop-portal reads from a scope's name (its
    /// pattern, `^app-(?:[[:alnum:]]+\-)?(.+?)(?:\-[[:alnum:]]*)\.scope$`,
    /// then systemd's unescaping), for names with a launcher.
    fn portal_reads(unit: &str) -> String {
        let rest = unit.strip_prefix("app-").unwrap().strip_suffix(".scope").unwrap();
        let (_launcher, rest) = rest.split_once('-').unwrap();
        let (escaped, random) = rest.split_once('-').unwrap();
        assert!(random.chars().all(|c| c.is_ascii_alphanumeric()), "{unit}");
        let mut out = Vec::new();
        let b = escaped.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\' && b.get(i + 1) == Some(&b'x') {
                out.push(u8::from_str_radix(&escaped[i + 2..i + 4], 16).unwrap());
                i += 4;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn names_the_scope_for_the_portal() {
        assert_eq!(unit_name("google-chrome", 42), "app-olo-google\\x2dchrome-42.scope");
        assert_eq!(unit_name("org.gnome.Nautilus", 7), "app-olo-org.gnome.Nautilus-7.scope");
        for id in ["slack", "google-chrome", "org.gnome.Evolution-alarm-notify", "dev.zed.Zed", "a b+c"] {
            assert_eq!(portal_reads(&unit_name(id, 1234)), id);
        }
        assert!(ours("/home/ann/.local/bin/olo-chrome".as_ref()) && ours("olo-terminal".as_ref()));
        assert!(!ours("/usr/bin/gedit".as_ref()));
    }

    /// systemd's manager, as far as starting a scope goes.
    struct Started {
        name: String,
        mode: String,
        pids: Vec<u32>,
        collect: String,
        description: String,
        oom_policy: Option<String>,
    }

    struct Manager(std::sync::mpsc::Sender<Started>);

    #[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
    impl Manager {
        fn start_transient_unit(
            &self,
            name: String,
            mode: String,
            properties: Vec<(String, zbus::zvariant::OwnedValue)>,
            _aux: Vec<(String, Vec<(String, zbus::zvariant::OwnedValue)>)>,
        ) -> zbus::zvariant::OwnedObjectPath {
            let get = |k: &str| properties.iter().find(|(n, _)| n == k).map(|(_, v)| v.try_clone().unwrap());
            let pids: Vec<u32> = get("PIDs").and_then(|v| v.try_into().ok()).unwrap_or_default();
            let collect: String = get("CollectMode").and_then(|v| v.try_into().ok()).unwrap_or_default();
            let description: String = get("Description").and_then(|v| v.try_into().ok()).unwrap_or_default();
            let oom_policy: Option<String> = get("OOMPolicy").and_then(|v| v.try_into().ok());
            let _ = self.0.send(Started { name, mode, pids, collect, description, oom_policy });
            zbus::zvariant::OwnedObjectPath::try_from("/org/freedesktop/systemd1/job/1").unwrap()
        }
    }

    fn private_manager() -> (zbus::blocking::Connection, zbus::blocking::Connection, mpsc::Receiver<Started>) {
        // A stand-in for systemd at the other end of a private connection.
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let guid = zbus::Guid::generate();
        let server = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(a).server(guid).unwrap().p2p().serve_at("/org/freedesktop/systemd1", Manager(tx)).unwrap().build().unwrap()
        });
        let bus = zbus::blocking::connection::Builder::async_io_unix_stream(b).p2p().method_timeout(PATIENCE).build().unwrap();
        (bus, server.join().unwrap(), rx)
    }

    #[test]
    fn a_command_waits_for_the_last_scope_but_never_for_the_open_app() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let (bus, _server, requests) = private_manager();
        let mut batch = Pending::default();
        let (mut exited, mut live) = {
            let _guard = crate::TEST_CHILD_SPAWN.lock().unwrap();
            let exited = Command::new("/bin/true").env_clear().spawn().unwrap();
            let live = Command::new("/bin/cat").env_clear().stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
            (exited, live)
        };
        let mut input = live.stdin.take().unwrap();
        let pid = live.id();
        assert!(exited.wait().unwrap().success());
        let other = bus.clone();
        submit(exited, "org.example.Gone", Some(&mut batch), move || Ok(other));

        // Hold the private connection open while the launcher is ready to exit.
        let (release, blocked) = mpsc::channel();
        let (waiting, ready) = mpsc::channel();
        let (done, returned) = mpsc::channel();
        submit(live, "org.example.Reader", Some(&mut batch), move || {
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(bus)
        });
        std::thread::spawn(move || {
            waiting.send(()).unwrap();
            batch.finish();
            done.send(()).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(returned.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Timeout));
        release.send(()).unwrap();
        returned.recv_timeout(Duration::from_secs(1)).expect("the launcher waited for the app to quit");
        let got = requests.try_recv().expect("the launcher left before its last scope reached the manager");
        assert_eq!((got.name, got.pids), (unit_name("org.example.Reader", pid), vec![pid]));
        assert!(requests.try_recv().is_err(), "a scope was requested for the exited process");
        input.write_all(b"still running").unwrap();
    }

    #[test]
    fn asks_systemd_for_the_scope() {
        let (bus, _server, rx) = private_manager();
        start(&bus, &unit_name("dev.zed.Zed", 4321), 4321).unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((got.name.as_str(), got.mode.as_str(), got.pids, got.collect.as_str(), got.oom_policy), ("app-olo-dev.zed.Zed-4321.scope", "fail", vec![4321], "inactive-or-failed", None));

        // Multiple PIDs with OOMPolicy=continue (e.g. moving Codex's daemon
        // and its helper out of olo-pool.service into a scope of their own).
        start_with(&bus, "codex-app-server-100-99.scope", &[100, 101], "Codex app-server daemon", true).unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            (got.name.as_str(), got.mode.as_str(), got.pids, got.collect.as_str(), got.description.as_str(), got.oom_policy.as_deref()),
            ("codex-app-server-100-99.scope", "fail", vec![100, 101], "inactive-or-failed", "Codex app-server daemon", Some("continue"))
        );
    }

    /// The person's own systemd, with a throwaway process: its scope is
    /// gone when the process is. Only when asked for (`--ignored`).
    #[test]
    #[ignore = "starts a scope in the session's systemd"]
    fn a_real_scope() {
        let mut child = std::process::Command::new("/bin/sleep").arg("3").spawn().unwrap();
        let pid = child.id();
        let bus = zbus::blocking::connection::Builder::session().unwrap().method_timeout(PATIENCE).build().unwrap();
        start(&bus, &unit_name("org.example.Olo-Scope-Test", pid), pid).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        println!("{cgroup}");
        assert!(cgroup.trim_end().ends_with(&format!("/app-olo-org.example.Olo\\x2dScope\\x2dTest-{pid}.scope")), "{cgroup}");
        child.wait().unwrap();
    }
}

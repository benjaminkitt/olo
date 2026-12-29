//! logind: restart, shut down, sleep, and inhibitor locks (what keeps the
//! machine awake while caffeinated).

use std::os::{
    fd::OwnedFd,
    linux::net::SocketAddrExt,
    unix::net::{SocketAddr, UnixListener, UnixStream},
};

use crate::{Result, bus};

const DEST: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";

fn manager(method: &str) -> Result<()> {
    // `interactive`: let polkit ask if the policy wants a password.
    bus::call::<_, ()>(bus::system()?, DEST, PATH, MANAGER, method, &(true,))
}

pub fn reboot() -> Result<()> {
    manager("Reboot")
}

/// Have account `uid`'s user manager start with the computer and stay
/// when they log out (`loginctl enable-linger`), or not. Root's to ask:
/// polkit isn't asked (`interactive` false).
pub fn set_user_linger(uid: u32, on: bool) -> Result<()> {
    bus::call::<_, ()>(bus::system()?, DEST, PATH, MANAGER, "SetUserLinger", &(uid, on, false))
}

pub fn power_off() -> Result<()> {
    manager("PowerOff")
}

/// Restart at once (the power button held: `PowerAction::RestartNow`):
/// Olo's helper unit (`olo-power-now@reboot.service`, which the person at
/// the computer may start without a password: `systemctl --force reboot`,
/// programs ended, disks written out, no orderly stop), else as
/// [`reboot`] if it isn't installed or isn't let.
pub fn reboot_now() -> Result<()> {
    at_once("reboot").or_else(|e| {
        tracing::info!("power: Olo's helper didn't restart at once ({e}): restarting in order");
        reboot()
    })
}

/// Shut down at once, as [`reboot_now`] restarts.
pub fn power_off_now() -> Result<()> {
    at_once("poweroff").or_else(|e| {
        tracing::info!("power: Olo's helper didn't shut down at once ({e}): shutting down in order");
        power_off()
    })
}

fn at_once(what: &str) -> Result<()> {
    crate::systemd::start_stop(&format!("olo-power-now@{what}.service"), true)
}

/// Olo's helper for restarting and shutting down at once is installed
/// (Olo Doctor's "power-now").
pub fn helper_installed() -> bool {
    std::path::Path::new(olo_protocol::power_button::HELPER_UNIT_PATH).exists()
}

pub fn suspend() -> Result<()> {
    manager("Suspend")
}

/// An inhibitor lock; dropping it releases the lock.
#[derive(Debug)]
pub struct Inhibitor(#[allow(dead_code)] OwnedFd);

fn inhibit_on(conn: &zbus::blocking::Connection, what: &str, who: &str, why: &str, block: bool) -> Result<Inhibitor> {
    inhibit_mode(conn, what, who, why, if block { "block" } else { "delay" })
}

fn inhibit_mode(conn: &zbus::blocking::Connection, what: &str, who: &str, why: &str, mode: &str) -> Result<Inhibitor> {
    let fd: zvariant::OwnedFd = bus::call(conn, DEST, PATH, MANAGER, "Inhibit", &(what, who, why, mode))?;
    Ok(Inhibitor(fd.into()))
}

/// Take an inhibitor lock. `what` is a colon-separated list from
/// "shutdown", "sleep", "idle", "handle-lid-switch", …; `block` stops the
/// action outright, otherwise it is only delayed.
pub fn inhibit(what: &str, who: &str, why: &str, block: bool) -> Result<Inhibitor> {
    inhibit_on(bus::system()?, what, who, why, block)
}

/// A lock that keeps the computer from going to sleep on its own while
/// it lives, and still lets a person put it to sleep: logind's
/// `block-weak` (since systemd 257 a `block` lock also stops its owner's
/// explicit Sleep). Older logind rejects `block-weak` and allows Sleep
/// with `block`, which is taken there.
pub fn sleep_lock(who: &str, why: &str) -> Result<Inhibitor> {
    sleep_lock_on(bus::system()?, who, why)
}

fn sleep_lock_on(conn: &zbus::blocking::Connection, who: &str, why: &str) -> Result<Inhibitor> {
    match inhibit_mode(conn, "sleep", who, why, "block-weak") {
        Err(zbus::Error::MethodError(name, Some(reason), _)) if name.as_str() == "org.freedesktop.DBus.Error.InvalidArgs" && reason == "Invalid mode specification block-weak" => {
            inhibit_mode(conn, "sleep", who, why, "block")
        }
        answer => answer,
    }
}

/// Keep each lock we can get, even if the other needs permission.
pub struct StayAwake {
    _idle: Option<Inhibitor>,
    _sleep: Option<Inhibitor>,
}

pub fn stay_awake(lid: bool) -> Result<StayAwake> {
    let conn = bus::system()?;
    let idle = inhibit_mode(conn, if lid { "idle:handle-lid-switch" } else { "idle" }, "Olo", "Caffeinated", "block");
    let sleep = sleep_lock_on(conn, "Olo", "Caffeinated");
    let _idle = idle.inspect_err(|e| tracing::warn!("Stay Awake: idle lock: {e}")).ok();
    let _sleep = sleep.inspect_err(|e| tracing::warn!("Stay Awake: sleep lock: {e}")).ok();
    Ok(StayAwake { _idle, _sleep })
}

pub enum Operation {
    Sleep,
    Restart,
    ShutDown,
}

pub enum Failure {
    Timeout,
    Dismissed,
    Denied,
    Blocked(Option<(String, String)>),
    Other(zbus::Error),
}

// logind can report the same denial for a policy refusal and a prompt
// the person dismissed. Deskbar listens only while the request is live.
// The agent connects when the prompt opens, so a late Cancel can't
// speak for a second attempt by the same Deskbar.
fn prompt_name(pid: u32, method: &str) -> String {
    format!("com.olodesktop.power.{pid}.{method}")
}

fn peer(stream: &UnixStream, program: &str) -> Option<i32> {
    // SAFETY: getuid has no preconditions.
    let pid = crate::polkit::check_peer(stream, unsafe { libc::getuid() }).ok()?;
    olo_protocol::passwords_link::sibling(pid, &[program]).then_some(pid)
}

pub(crate) struct Dismissal {
    stream: UnixStream,
    caller: u32,
}

impl Dismissal {
    pub(crate) fn for_prompt(action: &str, details: &std::collections::HashMap<String, String>) -> Option<Self> {
        let action = action.strip_prefix("org.freedesktop.login1.")?;
        let method = match action {
            "suspend" | "suspend-ignore-inhibit" | "suspend-multiple-sessions" => "Suspend",
            "reboot" | "reboot-ignore-inhibit" | "reboot-multiple-sessions" => "Reboot",
            "power-off" | "power-off-ignore-inhibit" | "power-off-multiple-sessions" => "PowerOff",
            _ => return None,
        };
        let subject: u32 = details.get("polkit.subject-pid")?.parse().ok()?;
        let caller: u32 = details.get("polkit.caller-pid")?.parse().ok()?;
        if subject == 0 || caller == 0 {
            return None;
        }
        let name = prompt_name(subject, method);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
        let stream = olo_protocol::UnixDeadlineStream::connect_abstract_until(name.as_bytes(), deadline).ok()?.into_stream();
        if peer(&stream, "olo-deskbar")? as u32 != subject {
            return None;
        }
        stream.set_nonblocking(true).ok()?;
        Some(Self { stream, caller })
    }

    pub(crate) fn dismissed(mut self) {
        use std::io::Write;
        // Before the denial goes back to logind. No password or
        // authentication cookie crosses this connection.
        let _ = self.stream.write_all(&self.caller.to_ne_bytes());
    }
}

fn listen(method: &str) -> Option<UnixListener> {
    let address = SocketAddr::from_abstract_name(prompt_name(std::process::id(), method)).ok()?;
    let listener = UnixListener::bind_addr(&address).ok()?;
    listener.set_nonblocking(true).ok()?;
    Some(listener)
}

async fn dismissed(listener: &UnixListener, conn: &zbus::Connection, denial: &zbus::Message) -> bool {
    use std::io::Read;
    // logind can check the ordinary action, other sessions and a
    // blocking inhibitor. An earlier successful prompt sent no bytes.
    for _ in 0..3 {
        let Ok((mut stream, _)) = listener.accept() else { return false };
        if peer(&stream, "olo-polkit-agent").is_none() || stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut caller = [0; 4];
        match stream.read(&mut caller) {
            Ok(0) => continue,
            Ok(4) => {}
            _ => return false,
        }
        let header = denial.header();
        let Some(sender) = header.sender() else { return false };
        let Ok(pid) = conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetConnectionUnixProcessID", &(sender.as_str(),)).await else {
            return false;
        };
        return pid.body().deserialize::<u32>().is_ok_and(|pid| pid == u32::from_ne_bytes(caller));
    }
    false
}

/// Bound the whole exchange, including the connection and any lock lookup.
/// Dropping the future on timeout leaves other system bus users alone.
pub fn request(operation: Operation, timeout: std::time::Duration) -> std::result::Result<(), Failure> {
    let deadline = async_io::Timer::after(timeout);
    async_io::block_on(futures_lite::future::or(ask(operation), async {
        deadline.await;
        Err(Failure::Timeout)
    }))
}

async fn ask(operation: Operation) -> std::result::Result<(), Failure> {
    let (method, what) = match operation {
        Operation::Sleep => ("Suspend", "sleep"),
        Operation::Restart => ("Reboot", "shutdown"),
        Operation::ShutDown => ("PowerOff", "shutdown"),
    };
    let conn = zbus::Connection::system().await.map_err(Failure::Other)?;
    let prompts = listen(method);
    let Err(error) = conn.call_method(Some(DEST), PATH, Some(MANAGER), method, &(true,)).await else { return Ok(()) };
    match &error {
        zbus::Error::MethodError(name, _, _) if name.as_str() == "org.freedesktop.login1.BlockedByInhibitorLock" => {}
        // systemd v257, src/login/logind-dbus.c:1938-1939, uses AccessDenied
        // with one fixed message. v258 gave this refusal its own error name.
        zbus::Error::MethodError(name, reason, denial) if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied" => {
            if reason.as_deref() != Some("Access denied due to active block inhibitor") {
                if let Some(prompts) = prompts
                    && dismissed(&prompts, &conn, denial).await
                {
                    return Err(Failure::Dismissed);
                }
                return Err(Failure::Denied);
            }
        }
        _ => return Err(Failure::Other(error)),
    }
    Err(Failure::Blocked(blocking_inhibitor(&conn, what).await.ok().flatten()))
}

async fn blocking_inhibitor(conn: &zbus::Connection, operation: &str) -> Result<Option<(String, String)>> {
    type Lock = (String, String, String, String, u32, u32);
    let reply = conn.call_method(Some(DEST), PATH, Some(MANAGER), "ListInhibitors", &()).await?;
    let locks: Vec<Lock> = reply.body().deserialize()?;
    Ok(locks.into_iter().find(|(what, _, _, mode, _, _)| mode == "block" && what.split(':').any(|part| part == operation)).map(|(_, who, why, ..)| (who, why)))
}

/// Holds logind's `handle-lid-switch` inhibitor while an external display
/// is connected.
#[derive(Debug, Default)]
pub struct LidSwitch {
    held: Option<Inhibitor>,
}

impl LidSwitch {
    pub fn held(&self) -> bool {
        self.held.is_some()
    }

    /// Hold or release the inhibitor. `renew` replaces a lock logind may
    /// have dropped; a failed renewal keeps the old lock.
    pub fn sync(&mut self, wanted: bool, renew: bool) -> Result<()> {
        if !wanted {
            self.held = None;
            return Ok(());
        }
        self.sync_on(bus::system()?, renew)
    }

    fn sync_on(&mut self, conn: &zbus::blocking::Connection, renew: bool) -> Result<()> {
        if self.held.is_none() || renew {
            self.held = Some(inhibit_on(conn, "handle-lid-switch", "Olo", "An external display is connected", true)?);
        }
        Ok(())
    }
}

/// What logind tells the session.
#[derive(Debug)]
pub enum LoginEvent {
    /// The machine is about to sleep. Suspend waits (up to logind's
    /// InhibitDelayMaxSec) until the guard is dropped: lock the screen first.
    Sleeping(Option<Inhibitor>),
    /// Back from sleep.
    Woke,
    /// `loginctl lock-session` and friends. (Unlock requests are ignored:
    /// only the password or a fingerprint unlocks.)
    Lock,
}

/// Our logind session: the one this process is in, else the user's
/// graphical one.
fn session_path(conn: &zbus::blocking::Connection) -> Result<zvariant::OwnedObjectPath> {
    bus::call(conn, DEST, PATH, MANAGER, "GetSessionByPID", &(std::process::id(),)).or_else(|_| {
        let (_, path): (String, zvariant::OwnedObjectPath) = bus::property(conn, DEST, "/org/freedesktop/login1/user/self", "org.freedesktop.login1.User", "Display")?;
        Ok(path)
    })
}

/// Watch logind on two threads (sleep, and the session's lock requests),
/// calling `on` for each event. Holds a sleep delay lock between sleeps.
pub fn watch_login(on: impl Fn(LoginEvent) + Send + Sync + 'static) -> Result<()> {
    let conn = bus::system()?;
    let on = std::sync::Arc::new(on);
    let manager = zbus::blocking::Proxy::new(conn, DEST, PATH, MANAGER)?;
    let mut sleeps = manager.receive_signal("PrepareForSleep")?;
    let delay = || inhibit("sleep", "Olo", "Locking the screen", false).ok();
    let mut guard = delay();
    let sleep_on = on.clone();
    std::thread::Builder::new().name("logind-sleep".into()).spawn(move || {
        for msg in sleeps.by_ref() {
            let Ok(start) = msg.body().deserialize::<bool>() else { continue };
            if start {
                sleep_on(LoginEvent::Sleeping(guard.take()));
            } else {
                guard = delay();
                sleep_on(LoginEvent::Woke);
            }
        }
    })?;
    let session = session_path(conn)?;
    let proxy = zbus::blocking::Proxy::new(conn, DEST, session, "org.freedesktop.login1.Session")?;
    let mut locks = proxy.receive_signal("Lock")?;
    std::thread::Builder::new().name("logind-lock".into()).spawn(move || {
        for _ in locks.by_ref() {
            on(LoginEvent::Lock);
        }
    })?;
    Ok(())
}

/// `woke` called each time the computer is back from sleep (logind's
/// `PrepareForSleep(false)`), on a thread of its own; nothing is held
/// back meanwhile (no inhibitor).
pub fn watch_wake(woke: impl Fn() + Send + 'static) -> Result<()> {
    let conn = bus::system()?;
    let manager = zbus::blocking::Proxy::new(conn, DEST, PATH, MANAGER)?;
    let mut sleeps = manager.receive_signal("PrepareForSleep")?;
    std::thread::Builder::new().name("logind-wake".into()).spawn(move || {
        for msg in sleeps.by_ref() {
            if msg.body().deserialize::<bool>().is_ok_and(|start| !start) {
                woke();
            }
        }
    })?;
    Ok(())
}

/// Follow logind's lid switch without taking over its sleep policy.
/// `refreshed` is called when logind returns or the computer wakes, so the
/// caller can take back locks logind dropped.
pub fn watch_lid(changed: impl Fn(bool) + Send + 'static, refreshed: impl Fn() + Send + 'static) -> Result<()> {
    watch_lid_thread(zbus::blocking::Connection::system, changed, refreshed).map(|_| ())
}

#[cfg(test)]
fn watch_lid_on(conn: zbus::blocking::Connection, changed: impl Fn(bool) + Send + 'static, refreshed: impl Fn() + Send + 'static) -> Result<std::thread::JoinHandle<()>> {
    watch_lid_thread(move || Ok(conn), changed, refreshed)
}

fn watch_lid_thread(
    connect: impl FnOnce() -> zbus::Result<zbus::blocking::Connection> + Send + 'static,
    changed: impl Fn(bool) + Send + 'static,
    refreshed: impl Fn() + Send + 'static,
) -> Result<std::thread::JoinHandle<()>> {
    let handle = std::thread::Builder::new().name("logind-lid".into()).spawn(move || match connect() {
        Ok(conn) => {
            if let Err(e) = follow_lid(&conn, changed, refreshed) {
                tracing::warn!("not watching the lid: {e}");
            }
        }
        Err(e) => tracing::warn!("not watching the lid: {e}"),
    })?;
    Ok(handle)
}

#[cfg(test)]
mod lid_watch;

fn follow_lid(conn: &zbus::blocking::Connection, changed: impl Fn(bool), refreshed: impl Fn()) -> Result<()> {
    // Subscribe on the watcher's own connection before reading the switch.
    // A new owner of the name or a wake can recover a missed lid change.
    let messages = zbus::blocking::MessageIterator::from(conn);
    for rule in [
        format!("type='signal',sender='{DEST}',path='{PATH}',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='{MANAGER}'"),
        format!("type='signal',sender='{DEST}',path='{PATH}',interface='{MANAGER}',member='PrepareForSleep'"),
        format!("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{DEST}'"),
    ] {
        bus::call::<_, ()>(conn, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "AddMatch", &(rule,))?;
    }
    let mut last = None;
    let mut report = |force: bool| {
        // Retry a transient failure once. After that only another signal
        // starts a read, even if the service stays unavailable.
        let read = || bus::property::<bool>(conn, DEST, PATH, MANAGER, "LidClosed");
        match read().or_else(|_| read()) {
            Ok(closed) => {
                if last.replace(closed) != Some(closed) {
                    changed(closed);
                }
            }
            Err(e) => tracing::warn!("couldn't read the lid switch: {e}"),
        }
        if force {
            refreshed();
        }
    };
    report(false);
    for message in messages {
        let msg = message?;
        if msg.message_type() != zbus::message::Type::Signal {
            continue;
        }
        let (read, force) = match msg.header().member().map(|m| m.as_str()) {
            Some("PropertiesChanged") => (
                msg.body()
                    .deserialize::<(String, std::collections::HashMap<String, zvariant::OwnedValue>, Vec<String>)>()
                    .is_ok_and(|(interface, values, invalidated)| interface == MANAGER && (values.contains_key("LidClosed") || invalidated.iter().any(|name| name == "LidClosed"))),
                false,
            ),
            Some("PrepareForSleep") => (msg.body().deserialize::<bool>().is_ok_and(|start| !start), true),
            Some("NameOwnerChanged") => (msg.body().deserialize::<(String, String, String)>().is_ok_and(|(name, _, owner)| name == DEST && !owner.is_empty()), true),
            _ => (false, false),
        };
        if read {
            report(force);
        }
    }
    Ok(())
}

/// End every login of user `uid` (logind's `TerminateUser`): Olo's login
/// screen ends what an earlier run of it left of its own user's sessions
/// (a greeter still drawing on the screen when it starts again).
pub fn terminate_user(uid: u32) -> Result<()> {
    bus::call::<_, ()>(bus::system()?, DEST, PATH, MANAGER, "TerminateUser", &(uid,))
}

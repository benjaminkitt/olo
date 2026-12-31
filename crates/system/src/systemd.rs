//! The system's systemd manager: what a unit is doing, and starting,
//! stopping, enabling and disabling it (as root, or as whoever polkit
//! lets). The session's own (user) manager is in env.rs.

use std::time::{Duration, Instant};

use crate::{Result, bus};

const SYSTEMD: &str = "org.freedesktop.systemd1";
const MANAGER: &str = "/org/freedesktop/systemd1";
const MANAGER_IFACE: &str = "org.freedesktop.systemd1.Manager";
const UNIT_IFACE: &str = "org.freedesktop.systemd1.Unit";

/// A system unit as systemd sees it.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UnitState {
    /// There is such a unit (its LoadState isn't "not-found").
    pub loaded: bool,
    pub active: bool,
    /// Starts at boot, or with something that does (enabled, linked,
    /// static).
    pub enabled: bool,
    /// Its unit file.
    pub path: Option<String>,
}

fn unit_path(conn: &zbus::blocking::Connection, name: &str) -> Result<zvariant::OwnedObjectPath> {
    bus::call(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "LoadUnit", &(name,))
}

/// What a unit is doing (one that isn't there comes back `loaded:
/// false`); Err only when systemd can't be asked.
pub fn unit_state(name: &str) -> Result<UnitState> {
    let conn = bus::system()?;
    let path = unit_path(conn, name)?;
    let prop = |p: &str| bus::property::<String>(conn, SYSTEMD, path.as_str(), UNIT_IFACE, p);
    if prop("LoadState")? == "not-found" {
        return Ok(UnitState::default());
    }
    let active = prop("ActiveState")?;
    let file = prop("UnitFileState")?;
    Ok(UnitState {
        loaded: true,
        active: matches!(active.as_str(), "active" | "activating" | "reloading"),
        enabled: matches!(file.as_str(), "enabled" | "enabled-runtime" | "linked" | "linked-runtime" | "alias" | "indirect" | "static"),
        path: prop("FragmentPath").ok().filter(|p| !p.is_empty()),
    })
}

fn active_state(name: &str) -> Result<String> {
    let conn = bus::system()?;
    let path = unit_path(conn, name)?;
    bus::property(conn, SYSTEMD, path.as_str(), UNIT_IFACE, "ActiveState")
}

/// Read both states in one reply. A service can move from starting to
/// waiting for an automatic retry while its active state stays “activating”.
pub fn active_and_sub_state(name: &str) -> Result<(String, String)> {
    active_and_sub_state_on(bus::system()?, name)
}

fn active_and_sub_state_on(conn: &zbus::blocking::Connection, name: &str) -> Result<(String, String)> {
    let path = unit_path(conn, name)?;
    let mut state: std::collections::HashMap<String, zvariant::OwnedValue> = bus::call(conn, SYSTEMD, path.as_str(), "org.freedesktop.DBus.Properties", "GetAll", &(UNIT_IFACE,))?;
    let mut text = |key: &str| state.remove(key).and_then(|v| String::try_from(v).ok()).filter(|s| !s.is_empty()).ok_or_else(|| zbus::Error::Failure(format!("{name} did not report {key}")));
    Ok((text("ActiveState")?, text("SubState")?))
}

/// A service waiting for an automatic retry can still be activating
/// after a failed start. Only count a service that reached active.
pub fn running(name: &str) -> bool {
    active_state(name).is_ok_and(|s| matches!(s.as_str(), "active" | "reloading"))
}

/// Whether a unit stands failed (its last start or run went wrong).
/// False where it can't be asked.
pub fn failed(name: &str) -> bool {
    active_state(name).is_ok_and(|s| s == "failed")
}

/// Start (`start` true) or stop a unit, and wait (up to five seconds)
/// for it to get there, so what is asked straight after sees it.
pub fn start_stop(name: &str, start: bool) -> Result<()> {
    let method = if start { "StartUnit" } else { "StopUnit" };
    bus::call::<_, zvariant::OwnedObjectPath>(bus::system()?, SYSTEMD, MANAGER, MANAGER_IFACE, method, &(name, "replace"))?;
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if unit_state(name).is_ok_and(|s| s.active == start) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Start a unit and wait (at most `limit`) for its job to be done,
/// whatever came of it: what was started is then there to look at, or
/// isn't. A unit left failed by an earlier try is tried afresh (its
/// start limit forgotten: `ResetFailedUnit`).
pub fn start_afresh(name: &str, limit: Duration) -> Result<()> {
    let conn = bus::system()?;
    let _ = bus::call::<_, ()>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "ResetFailedUnit", &(name,));
    let job = bus::call::<_, zvariant::OwnedObjectPath>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "StartUnit", &(name, "replace"))?;
    wait_for_job(&job, limit);
    Ok(())
}

/// Restart a unit (start it if it isn't running), and wait (up to five
/// seconds) for it to be running.
pub fn restart(name: &str) -> Result<()> {
    let job = bus::call::<_, zvariant::OwnedObjectPath>(bus::system()?, SYSTEMD, MANAGER, MANAGER_IFACE, "RestartUnit", &(name, "replace"))?;
    // Its job done (a one-shot that stays active, such as
    // systemd-sysusers, is active before it runs again: Olo Setup made a
    // folder for a user not made yet, 2026-11-07).
    wait_for_job(&job, Duration::from_secs(60));
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if unit_state(name).is_ok_and(|s| s.active) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Leave a stopped service stopped, including one that stopped since the caller
/// last checked its state. Only the manager can make that choice atomically.
pub fn try_restart(name: &str) -> Result<()> {
    let job = request_try_restart(bus::system()?, name)?;
    wait_for_job(&job, Duration::from_secs(60));
    Ok(())
}

fn request_try_restart(conn: &zbus::blocking::Connection, name: &str) -> Result<zvariant::OwnedObjectPath> {
    bus::call(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "TryRestartUnit", &(name, "replace"))
}

#[cfg(test)]
#[test]
fn restarting_an_inactive_service_does_not_start_it() {
    use zbus::blocking::connection::Builder;
    struct Manager;

    #[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
    impl Manager {
        fn try_restart_unit(&self, name: &str, mode: &str) -> zvariant::OwnedObjectPath {
            assert_eq!((name, mode), ("ssh.service", "replace"));
            zvariant::OwnedObjectPath::try_from("/job/1").unwrap()
        }
    }

    // Only TryRestartUnit may be sent. RestartUnit would start an idle service.
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    let server = std::thread::spawn(move || Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p().serve_at(MANAGER, Manager).unwrap().build().unwrap());
    let client = Builder::async_io_unix_stream(b).p2p().build().unwrap();
    let _server = server.join().unwrap();
    assert_eq!(request_try_restart(&client, "ssh.service").unwrap().as_str(), "/job/1");
}

/// Wait (at most `limit`) for systemd's job `job` to be done: its object
/// is gone once it has.
fn wait_for_job(job: &zvariant::OwnedObjectPath, limit: Duration) {
    let Ok(conn) = bus::system() else { return };
    let until = Instant::now() + limit;
    while Instant::now() < until {
        let there: Result<zvariant::OwnedValue> = bus::call(conn, SYSTEMD, job.as_str(), "org.freedesktop.DBus.Properties", "Get", &("org.freedesktop.systemd1.Job", "State"));
        if there.is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Have a unit start at boot (`enable` true), or not.
pub fn enable(name: &str, enable: bool) -> Result<()> {
    let conn = bus::system()?;
    if enable {
        bus::call::<_, (bool, Vec<(String, String, String)>)>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "EnableUnitFiles", &(vec![name], false, true))?;
    } else {
        bus::call::<_, Vec<(String, String, String)>>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "DisableUnitFiles", &(vec![name], false))?;
    }
    Ok(())
}

/// Make target `name` what the computer starts to (`SetDefaultTarget`,
/// as `systemctl set-default` does).
pub fn set_default(name: &str) -> Result<()> {
    bus::call::<_, Vec<(String, String, String)>>(bus::system()?, SYSTEMD, MANAGER, MANAGER_IFACE, "SetDefaultTarget", &(name, true)).map(|_| ())
}

/// Have systemd read its unit files again (after one is removed).
pub fn reload() -> Result<()> {
    bus::call::<_, ()>(bus::system()?, SYSTEMD, MANAGER, MANAGER_IFACE, "Reload", &())
}

/// A unit of the person's own (user) manager, as it stands: whether
/// there's one, its state ("active", "inactive", "failed",
/// "activating") and sub-state ("running", "dead"), since when (µs since
/// 1970), its main process, the memory it holds.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UserUnit {
    pub loaded: bool,
    pub active: String,
    pub sub: String,
    pub since_us: u64,
    pub pid: u32,
    pub memory: Option<u64>,
}

impl UserUnit {
    pub fn running(&self) -> bool {
        self.active == "active"
    }
}

/// User unit `name` as it stands (one that isn't there comes back
/// `loaded: false`); Err only when the user manager can't be asked.
pub fn user_unit(name: &str) -> Result<UserUnit> {
    let conn = bus::session()?;
    user_unit_at(conn, &unit_path(conn, name)?)
}

fn user_unit_at(conn: &zbus::blocking::Connection, path: &zvariant::OwnedObjectPath) -> Result<UserUnit> {
    let text = |p: &str| bus::property::<String>(conn, SYSTEMD, path.as_str(), UNIT_IFACE, p);
    if text("LoadState")? == "not-found" {
        return Ok(UserUnit::default());
    }
    const SERVICE: &str = "org.freedesktop.systemd1.Service";
    Ok(UserUnit {
        loaded: true,
        active: text("ActiveState")?,
        sub: text("SubState").unwrap_or_default(),
        since_us: bus::property::<u64>(conn, SYSTEMD, path.as_str(), UNIT_IFACE, "ActiveEnterTimestamp").unwrap_or(0),
        pid: bus::property::<u32>(conn, SYSTEMD, path.as_str(), SERVICE, "MainPID").unwrap_or(0),
        memory: bus::property::<u64>(conn, SYSTEMD, path.as_str(), SERVICE, "MemoryCurrent").ok().filter(|m| *m != u64::MAX),
    })
}

/// Read the service only when it has no pending job. An inactive
/// service can already have a start queued.
pub(crate) fn settled_user_unit(name: &str) -> Result<UserUnit> {
    settled_user_unit_on(bus::session()?, name)?.ok_or_else(|| zbus::Error::Failure(format!("{name} has a pending job")))
}

fn settled_user_unit_on(conn: &zbus::blocking::Connection, name: &str) -> Result<Option<UserUnit>> {
    let path = unit_path(conn, name)?;
    if user_job_pending(conn, &path)? {
        return Ok(None);
    }
    user_unit_at(conn, &path).map(Some)
}

fn user_job_pending(conn: &zbus::blocking::Connection, path: &zvariant::OwnedObjectPath) -> Result<bool> {
    let (job, _): (u32, zvariant::OwnedObjectPath) = bus::property(conn, SYSTEMD, path.as_str(), UNIT_IFACE, "Job")?;
    Ok(job != 0)
}

/// The service's process, zero while a job is pending without a
/// process, or None when it has stopped and no job is queued.
pub fn user_service_pid(name: &str) -> Result<Option<u32>> {
    user_service_pid_on(bus::session()?, name)
}

fn user_service_pid_on(conn: &zbus::blocking::Connection, name: &str) -> Result<Option<u32>> {
    let path = unit_path(conn, name)?;
    let unit = user_unit_at(conn, &path)?;
    if !unit.loaded {
        return Ok(None);
    }
    if matches!(unit.active.as_str(), "inactive" | "failed") {
        return Ok(user_job_pending(conn, &path)?.then_some(0));
    }
    Ok(Some(unit.pid))
}

#[cfg(test)]
mod user_service_tests {
    use super::*;
    use zbus::blocking::connection::Builder;
    use zvariant::OwnedObjectPath;

    fn services() -> (zbus::blocking::Connection, zbus::blocking::Connection) {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Manager;
        #[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
        impl Manager {
            fn load_unit(&self, name: &str) -> OwnedObjectPath {
                OwnedObjectPath::try_from(format!("/{}", name.strip_suffix(".service").unwrap())).unwrap()
            }
            fn stop_unit(&self, _name: &str, _mode: &str) -> OwnedObjectPath {
                OwnedObjectPath::try_from("/job/1").unwrap()
            }
            fn start_unit(&self, _name: &str, _mode: &str) -> OwnedObjectPath {
                OwnedObjectPath::try_from("/job/2").unwrap()
            }
            fn restart_unit(&self, _name: &str, _mode: &str) -> OwnedObjectPath {
                OwnedObjectPath::try_from("/job/3").unwrap()
            }
        }

        struct Unit {
            name: &'static str,
            pending: AtomicBool,
            seen: AtomicBool,
        }
        #[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
        impl Unit {
            #[zbus(property)]
            fn load_state(&self) -> &'static str {
                "loaded"
            }
            #[zbus(property)]
            fn active_state(&self) -> &'static str {
                match self.name {
                    "stopping" if !self.seen.swap(true, Ordering::Relaxed) => "deactivating",
                    "starting" if !self.seen.swap(true, Ordering::Relaxed) => "activating",
                    "retry" => "activating",
                    "stopping" | "stopped" | "queued" => "inactive",
                    "failed" => "failed",
                    _ => "active",
                }
            }
            #[zbus(property)]
            fn sub_state(&self) -> &'static str {
                if self.name == "retry" { "auto-restart" } else { "" }
            }
            #[zbus(property)]
            fn active_enter_timestamp(&self) -> u64 {
                if self.name == "fresh" && self.seen.swap(true, Ordering::Relaxed) { 11 } else { 10 }
            }
            #[zbus(property)]
            fn job(&self) -> (u32, OwnedObjectPath) {
                let pending = self.name == "queued" || self.pending.swap(false, Ordering::Relaxed);
                (u32::from(pending), OwnedObjectPath::try_from(if pending { "/job/1" } else { "/" }).unwrap())
            }
        }

        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut builder = Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p().serve_at(MANAGER, Manager).unwrap();
            for name in ["queued", "stopped", "stopping", "starting", "failed", "stale", "fresh", "retry"] {
                let unit = Unit { name, pending: AtomicBool::new(name == "stopping"), seen: AtomicBool::new(false) };
                builder = builder.serve_at(format!("/{name}"), unit).unwrap();
            }
            builder.build().unwrap()
        });
        let client = Builder::async_io_unix_stream(b).p2p().method_timeout(Duration::from_secs(5)).build().unwrap();
        (client, server.join().unwrap())
    }

    #[test]
    fn an_inactive_user_service_can_still_have_a_start_job() {
        let (client, _server) = services();
        assert_eq!(user_service_pid_on(&client, "queued.service").unwrap(), Some(0));
        assert_eq!(user_service_pid_on(&client, "stopped.service").unwrap(), None);
    }

    #[test]
    fn an_automatic_retry_is_distinct_from_an_unknown_substate() {
        let (client, _server) = services();
        let state = active_and_sub_state_on(&client, "retry.service").unwrap();
        assert_eq!((state.0.as_str(), state.1.as_str()), ("activating", "auto-restart"));
        assert!(active_and_sub_state_on(&client, "starting.service").is_err());
    }

    #[test]
    fn a_user_job_waits_for_the_requested_service_state() {
        let (client, _server) = services();
        let job = |name, method, limit| user_job_on(&client, name, method, limit);
        let wait = Duration::from_secs(5);
        assert_eq!(job("stopping.service", "StopUnit", wait).unwrap().active, "inactive");
        assert!(job("starting.service", "StartUnit", wait).unwrap().running());
        assert_eq!(job("failed.service", "StartUnit", wait).unwrap().active, "failed");
        assert!(job("failed.service", "StopUnit", wait).is_err());
        assert_eq!(job("fresh.service", "RestartUnit", wait).unwrap().since_us, 11);
        for (name, method) in [("queued.service", "StopUnit"), ("stale.service", "RestartUnit")] {
            let result = job(name, method, Duration::from_millis(50));
            assert!(matches!(result, Err(zbus::Error::InputOutput(ref e)) if e.kind() == std::io::ErrorKind::TimedOut), "{name}: {result:?}");
        }
    }
}

/// Run a user service job on a worker. A failed start or restart
/// returns the failed unit so the caller can show its log. A stop
/// succeeds only once the service is inactive.
pub fn user_job(name: &str, method: &str) -> Result<UserUnit> {
    user_job_on(bus::session()?, name, method, Duration::from_secs(10))
}

fn user_job_on(conn: &zbus::blocking::Connection, name: &str, method: &str, limit: Duration) -> Result<UserUnit> {
    // A restart can still show the previous activation, even one from
    // a fraction of a second ago. Compare the manager's exact stamps.
    let previous = if method == "RestartUnit" {
        let path = unit_path(conn, name)?;
        Some(bus::property::<u64>(conn, SYSTEMD, path.as_str(), UNIT_IFACE, "ActiveEnterTimestamp")?)
    } else {
        None
    };
    bus::call::<_, zvariant::OwnedObjectPath>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, method, &(name, "replace"))?;
    let until = Instant::now() + limit;
    while Instant::now() < until {
        let state = settled_user_unit_on(conn, name)?;
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Some(unit) = state {
            match (method, unit.active.as_str()) {
                ("StopUnit", "inactive") => return Ok(unit),
                ("StopUnit", "failed") => return Err(zbus::Error::Failure(format!("{name} failed to stop"))),
                ("StopUnit", _) => {}
                (_, "failed") => return Ok(unit),
                (_, "active") if previous.is_none_or(|stamp| unit.since_us != 0 && unit.since_us != stamp) => return Ok(unit),
                _ => {}
            }
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("timed out waiting for {method} on {name}")).into())
}

/// Whether user unit `name` starts on its own ("enabled": a timer that
/// runs, a service at login); false for one that isn't there.
pub fn user_unit_enabled(name: &str) -> Result<bool> {
    let conn = bus::session()?;
    let state: String = bus::call(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "GetUnitFileState", &(name,)).unwrap_or_default();
    Ok(state == "enabled")
}

/// Have user unit `name` start on its own, and start it now
/// (`systemctl --user enable --now`). Starting one that runs does nothing.
pub fn user_enable(name: &str) -> Result<()> {
    let conn = bus::session()?;
    bus::call::<_, (bool, Vec<(String, String, String)>)>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "EnableUnitFiles", &(vec![name], false, true))?;
    bus::call::<_, ()>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "Reload", &())?;
    bus::call::<_, zvariant::OwnedObjectPath>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "StartUnit", &(name, "replace"))?;
    Ok(())
}

/// Stop user unit `name` and have it not start again on its own
/// (`systemctl --user disable --now`).
pub fn user_disable(name: &str) -> Result<()> {
    let conn = bus::session()?;
    bus::call::<_, Vec<(String, String, String)>>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "DisableUnitFiles", &(vec![name], false))?;
    bus::call::<_, ()>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "Reload", &())?;
    // (Stopped too, where it's running: a timer that isn't is fine.)
    let _ = bus::call::<_, zvariant::OwnedObjectPath>(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "StopUnit", &(name, "replace"));
    Ok(())
}

/// Have the person's own (user) manager read its unit files again: what
/// changed in them of a running unit's resource settings (a drop-in's
/// `MemorySwapMax`) is in force without the unit starting again.
pub fn user_reload() -> Result<()> {
    bus::call::<_, ()>(bus::session()?, SYSTEMD, MANAGER, MANAGER_IFACE, "Reload", &())
}

/// The unit of the person's own (user) manager process `pid` runs in,
/// from its cgroup ("…/user@1000.service/app.slice/build.service":
/// `build.service`); None for one outside it (the login session's scope,
/// where Olo runs, or the system's).
pub fn user_unit_of(pid: i32) -> Option<String> {
    read_user_unit(pid).ok().flatten()
}

/// `user_unit_of`, or an error where that can't be told now, which isn't
/// the same as being outside.
pub fn read_user_unit(pid: i32) -> std::io::Result<Option<String>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    Ok(text.lines().find_map(|l| l.strip_prefix("0::")).and_then(user_unit_in))
}

/// `user_unit_of`, from a cgroup's path.
pub fn user_unit_in(cgroup: &str) -> Option<String> {
    let (_, inside) = cgroup.split_once(".service/").filter(|(manager, _)| manager.rsplit('/').next().is_some_and(|m| m.starts_with("user@")))?;
    inside.split('/').rev().find(|part| part.ends_with(".service") || part.ends_with(".scope")).map(str::to_owned)
}

/// The user manager's unit `unit`'s CPU weight as set (None: not set,
/// its parent's default; Some(0): idle).
pub fn user_cpu_weight(unit: &str) -> Result<Option<u64>> {
    user_cpu_property(unit, "CPUWeight")
}

/// Runtime CPU quota, in microseconds per second, on a background unit.
pub fn user_cpu_quota(unit: &str) -> Result<Option<u64>> {
    user_cpu_property(unit, "CPUQuotaPerSecUSec")
}

fn user_cpu_property(unit: &str, property: &str) -> Result<Option<u64>> {
    let conn = bus::session()?;
    let path: zvariant::OwnedObjectPath = bus::call(conn, SYSTEMD, MANAGER, MANAGER_IFACE, "GetUnit", &(unit,))?;
    let iface = if unit.ends_with(".scope") { "org.freedesktop.systemd1.Scope" } else { "org.freedesktop.systemd1.Service" };
    let value: zvariant::OwnedValue = bus::call(conn, SYSTEMD, path.as_str(), "org.freedesktop.DBus.Properties", "Get", &(iface, property))?;
    let weight = u64::try_from(value).map_err(|e| zbus::Error::Failure(e.to_string()))?;
    Ok((weight != u64::MAX).then_some(weight))
}

/// Set the user manager's unit `unit`'s CPU weight until it ends (or the
/// manager restarts): Some(0) idle (its cgroup's `cpu.idle`: it runs only
/// when no other cgroup beside it wants the processor), None back to its
/// default. The person's own manager: no privilege asked.
pub fn set_user_cpu_weight(unit: &str, weight: Option<u64>) -> Result<()> {
    set_user_cpu_property(unit, "CPUWeight", weight)
}

pub fn set_user_cpu_quota(unit: &str, quota: Option<u64>) -> Result<()> {
    set_user_cpu_property(unit, "CPUQuotaPerSecUSec", quota)
}

fn set_user_cpu_property(unit: &str, property: &str, value: Option<u64>) -> Result<()> {
    let props = vec![(property, zvariant::Value::U64(value.unwrap_or(u64::MAX)))];
    bus::call::<_, ()>(bus::session()?, SYSTEMD, MANAGER, MANAGER_IFACE, "SetUnitProperties", &(unit, true, props))
}

#[cfg(test)]
mod user_unit_tests {
    use super::*;

    #[test]
    fn a_processs_unit_is_read_from_its_cgroup() {
        assert_eq!(user_unit_in("/user.slice/user-1000.slice/user@1000.service/app.slice/shiftup-nightly.service").as_deref(), Some("shiftup-nightly.service"));
        assert_eq!(user_unit_in("/user.slice/user-1000.slice/user@1000.service/app.slice/app-com.google.Chrome-1967770.scope").as_deref(), Some("app-com.google.Chrome-1967770.scope"));
        assert_eq!(user_unit_in("/user.slice/user-1000.slice/user@1000.service/app.slice/kache.service/sub").as_deref(), Some("kache.service"));
        assert_eq!(user_unit_in("/user.slice/user-1000.slice/session-3.scope"), None, "the login session's: Olo's");
        assert_eq!(user_unit_in("/system.slice/dnf.service"), None, "the system's");
        assert_eq!(user_unit_in("/user.slice/user-1000.slice/user@1000.service/init.scope").as_deref(), Some("init.scope"));
    }

    /// On the person's own manager: a scope of this test's, holding a
    /// child of its own, made idle and put back, then gone with it.
    #[test]
    #[ignore = "asks the session's systemd"]
    fn a_units_weight_goes_idle_and_back() {
        use futures_lite::{StreamExt, future};
        use std::process::{Command, Stdio};

        // Keep the child in the scope until wait closes its input.
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let unit = format!("olo-test-weight-{}.scope", child.id());
        // A one-CPU quota keeps the CPU controller enabled. Otherwise
        // clearing the last weight in the slice can remove cpu.idle.
        let props = vec![("PIDs", zvariant::Value::from(vec![child.id()])), ("CPUQuotaPerSecUSec", zvariant::Value::U64(1_000_000))];
        let aux: Vec<(&str, Vec<(&str, zvariant::Value)>)> = Vec::new();
        // Listen before starting the scope. The job may finish before
        // StartTransientUnit returns its path.
        let started = async {
            let conn = zbus::Connection::session().await.unwrap();
            let manager = zbus::Proxy::new(&conn, SYSTEMD, MANAGER, MANAGER_IFACE).await.unwrap();
            let mut jobs = manager.receive_signal("JobRemoved").await.unwrap();
            manager.call_method("Subscribe", &()).await.unwrap();
            let job: zvariant::OwnedObjectPath = manager.call("StartTransientUnit", &(unit.as_str(), "fail", props, aux)).await.unwrap();
            loop {
                let signal = jobs.next().await.expect("systemd stopped sending job results");
                let (_, path, name, result): (u32, zvariant::OwnedObjectPath, String, String) = signal.body().deserialize().unwrap();
                if path == job {
                    assert_eq!(name, unit);
                    assert_eq!(result, "done", "starting {unit}");
                    break;
                }
            }
        };
        const HANG_GUARD: Duration = Duration::from_secs(75);
        async_io::block_on(future::or(started, async {
            async_io::Timer::after(HANG_GUARD).await;
            panic!("systemd did not finish starting {unit}");
        }));
        assert_eq!(user_unit_of(child.id() as i32).as_deref(), Some(unit.as_str()));
        assert_eq!(user_cpu_weight(&unit).unwrap(), None);
        set_user_cpu_weight(&unit, Some(0)).unwrap();
        assert_eq!(user_cpu_weight(&unit).unwrap(), Some(0));
        let cgroup = std::fs::read_to_string(format!("/proc/{}/cgroup", child.id())).unwrap();
        let dir = format!("/sys/fs/cgroup{}", cgroup.trim().strip_prefix("0::").unwrap());
        assert_eq!(std::fs::read_to_string(format!("{dir}/cpu.idle")).unwrap().trim(), "1");
        set_user_cpu_weight(&unit, None).unwrap();
        assert_eq!(user_cpu_weight(&unit).unwrap(), None);
        assert_eq!(std::fs::read_to_string(format!("{dir}/cpu.idle")).unwrap().trim(), "0");
        assert!(child.wait().unwrap().success());
    }
}

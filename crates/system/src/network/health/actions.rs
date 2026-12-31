//! Doctor runs these operations only after the person confirms a
//! particular finding. None of them rewrites a connection profile.

use super::*;
use crate::bus;
use crate::network::{self, NM, NM_PATH};
use std::time::Duration;
use zbus::blocking::Connection;
use zvariant::{ObjectPath, OwnedObjectPath};

const WRONG: &str = "The network changed. Check it again before continuing.";
const FAILED: &str = "NetworkManager did not confirm the change.";
const REFUSED: &str = "NetworkManager did not renew this connection.";
const CANCELED: &str = "The network repair was canceled.";
const STOPPED: &str = "Doctor stopped waiting. NetworkManager may still finish connecting.";
const TIMED_OUT: &str = "NetworkManager did not confirm the connection in time. Check Network again.";
const UNIT: &str = "NetworkManager.service";
const SYSTEMD: &str = "org.freedesktop.systemd1";
const MANAGER: &str = "/org/freedesktop/systemd1";
const MANAGER_API: &str = "org.freedesktop.systemd1.Manager";
const UNIT_API: &str = "org.freedesktop.systemd1.Unit";
const OTHER: &[&str] = &["systemd-networkd.service", "connman.service", "wicked.service", "networking.service", "network.service", "dhcpcd.service"];

fn connection() -> Result<Connection, String> {
    if evidence::private_desktop_without_fixture() {
        return Err(WRONG.to_owned());
    }
    // A private NetworkManager never uses the host's systemd instance.
    let builder = match std::env::var("OLO_NM_BUS") {
        Ok(address) if !address.is_empty() => zbus::blocking::connection::Builder::address(address.as_str()),
        _ => zbus::blocking::connection::Builder::system(),
    }
    .map_err(|_| FAILED)?;
    builder.method_timeout(Duration::from_secs(5)).build().map_err(|_| FAILED.to_owned())
}

fn manager(c: &Connection) -> Option<String> {
    zbus::blocking::fdo::DBusProxy::new(c).ok()?.get_name_owner(zbus::names::BusName::try_from(network::DEST).ok()?).ok().map(|n| n.to_string())
}

// A reply can time out after NetworkManager has acted. Keep the
// outcome uncertain, both for the initial call and for later reads.
fn renewal_error(error: zbus::Error, otherwise: &'static str) -> &'static str {
    match error {
        zbus::Error::InputOutput(e) if e.kind() == std::io::ErrorKind::TimedOut => TIMED_OUT,
        zbus::Error::MethodError(name, ..) if matches!(name.as_str(), "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout" | "org.freedesktop.DBus.Error.TimedOut") => TIMED_OUT,
        _ => otherwise,
    }
}

/// Activate the same profile on the same device. Do not first disconnect
/// it, and never fall back to creating a connection with default settings.
pub fn renew(request: &Request) -> Result<(), String> {
    renew_while(request, &|| false)
}

/// Run on the repair worker. Once NetworkManager has accepted the
/// request, cancellation only ends our wait for that activation.
pub fn renew_while(request: &Request, stopped: &dyn Fn() -> bool) -> Result<(), String> {
    if stopped() {
        return Err(CANCELED.into());
    }
    if request.action != Action::Renew {
        return Err(WRONG.to_owned());
    }
    let c = connection()?;
    let mut snapshot = super::super::observed::read(&c).map_err(|_| WRONG)?;
    let owner = snapshot.owner.clone().ok_or(WRONG)?;
    let view = inspect(&mut snapshot);
    let problem = view.problems.iter().find(|p| p.request().as_ref() == Some(request)).ok_or(WRONG)?;
    let local = problem.local.as_ref().ok_or(WRONG)?;
    let d = view.device(&local.path).ok_or(WRONG)?;
    let profile = ObjectPath::try_from(d.profile.as_deref().ok_or(WRONG)?).map_err(|_| WRONG)?;
    let device = ObjectPath::try_from(local.path.as_str()).map_err(|_| WRONG)?;
    let active: OwnedObjectPath = bus::property(&c, &owner, &local.path, network::DEVICE, "ActiveConnection").map_err(|_| WRONG)?;
    if d.active.as_deref() != Some(active.as_str()) || active.as_str() == "/" || profile.as_str() == "/" || manager(&c).as_deref() != Some(&owner) {
        return Err(WRONG.to_owned());
    }
    let root = ObjectPath::try_from("/").unwrap();
    if stopped() {
        return Err(CANCELED.into());
    }
    if matches!(problem.issue, Issue::MissingRoute | Issue::RepeatedLoss) {
        // Reapply can restore the default route without changing either
        // object path. Don't interrupt that connection with a new lease
        // if the route came back while Doctor was reading the journal.
        let latest = super::super::observed::read(&c).map_err(|_| WRONG)?;
        let current = for_route_repair(latest).ok_or(WRONG)?;
        let link = current.device(&local.path).ok_or(WRONG)?;
        if link.v4.lease_address != d.v4.lease_address || link.v4.lease_router != d.v4.lease_router || current.problem(&local.path).and_then(Problem::request).as_ref() != Some(request) {
            return Err(WRONG.to_owned());
        }
        if stopped() {
            return Err(CANCELED.into());
        }
    }
    let next: OwnedObjectPath = bus::call(&c, &owner, NM_PATH, NM, "ActivateConnection", &(profile, device, root)).map_err(|e| renewal_error(e, REFUSED))?;
    if next.as_str() == "/" {
        return Err(FAILED.to_owned());
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    let stop = async {
        // Only the local stop flag needs a timer. All changes on the
        // network arrive as signals, and only during this operation.
        loop {
            if stopped() {
                return Err(STOPPED.to_owned());
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(TIMED_OUT.to_owned());
            }
            async_io::Timer::at(deadline.min(now + Duration::from_millis(100))).await;
        }
    };
    let wait = async {
        match activation(c.inner(), &owner, next.as_str(), d).await {
            Ok(Activation::Ready) => Ok(()),
            Ok(Activation::Replaced) => Err(WRONG.to_owned()),
            Ok(Activation::Failed) => Err(REFUSED.to_owned()),
            Err(e) => Err(renewal_error(e, FAILED).to_owned()),
        }
    };
    zbus::block_on(futures_lite::future::or(stop, wait))
}

enum Activation {
    Ready,
    Replaced,
    Failed,
}

// A completed activation lets Doctor verify the route. It does not
// establish that the adapter has a working Internet connection.
async fn activation(c: &zbus::Connection, owner: &str, next: &str, expected: &ObservedDevice) -> crate::Result<Activation> {
    use futures_lite::StreamExt as _;
    use zbus::{MatchRule, message::Type};
    use zvariant::OwnedValue;
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    let device = expected.device.path.as_str();
    let bus = zbus::fdo::DBusProxy::new(c).await?;
    // This connection belongs to one renewal. Subscribe before the
    // first read in case the state changes as ActivateConnection returns.
    bus.add_match_rule(network::owner_changes()?).await?;
    bus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(owner)?.path(next)?.build()).await?;
    bus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(owner)?.path(device)?.interface(PROPERTIES)?.member("PropertiesChanged")?.arg(0, network::DEVICE)?.build()).await?;
    let mut events = zbus::MessageStream::from(c);
    let name = zbus::names::BusName::try_from(network::DEST).map_err(zbus::Error::from)?;
    if bus.get_name_owner(name.clone()).await?.as_str() != owner {
        return Ok(Activation::Replaced);
    }
    loop {
        let reply = c.call_method(Some(owner), next, Some(PROPERTIES), "GetAll", &(network::ACTIVE,)).await?;
        let mut active: std::collections::HashMap<String, OwnedValue> = reply.body().deserialize()?;
        match active.remove("State").and_then(|v| u32::try_from(v).ok()) {
            Some(2) => {
                let profile = active.remove("Connection").and_then(|v| OwnedObjectPath::try_from(v).ok());
                let uuid = active.remove("Uuid").and_then(|v| String::try_from(v).ok());
                let devices = active.remove("Devices").and_then(|v| Vec::<OwnedObjectPath>::try_from(v).ok());
                if profile.as_ref().map(|p| p.as_str()) != expected.profile.as_deref() || uuid != expected.uuid || !matches!(devices.as_deref(), Some([path]) if path.as_str() == device) {
                    return Ok(Activation::Replaced);
                }
                let layer = match expected.device.kind {
                    Kind::Ethernet => network::WIRED,
                    Kind::Wifi => network::WIRELESS,
                    Kind::Other => return Ok(Activation::Replaced),
                };
                let address: OwnedValue = c.call_method(Some(owner), device, Some(PROPERTIES), "Get", &(layer, "PermHwAddress")).await?.body().deserialize()?;
                let current: OwnedValue = c.call_method(Some(owner), device, Some(PROPERTIES), "Get", &(network::DEVICE, "ActiveConnection")).await?.body().deserialize()?;
                if mac(&String::try_from(address)?) != expected.permanent_mac.as_deref().and_then(mac)
                    || OwnedObjectPath::try_from(current)?.as_str() != next
                    || bus.get_name_owner(name).await?.as_str() != owner
                {
                    return Ok(Activation::Replaced);
                }
                return Ok(Activation::Ready);
            }
            Some(0 | 1) => {}
            _ => return Ok(Activation::Failed),
        }
        loop {
            let Some(event) = events.next().await else { return Ok(Activation::Failed) };
            let event = event?;
            if event.message_type() != Type::Signal {
                continue;
            }
            let h = event.header();
            if h.member().is_some_and(|n| n.as_str() == "NameOwnerChanged") {
                return Ok(Activation::Replaced);
            }
            if h.sender().is_some_and(|s| s.as_str() == owner) && h.path().is_some_and(|p| p.as_str() == next || p.as_str() == device) {
                break;
            }
        }
    }
}

#[derive(Debug)]
struct ServiceState {
    enabled: bool,
    active: String,
    invocation: Option<String>,
    unit_file: String,
}

fn unit(c: &Connection, name: &str) -> Option<ServiceState> {
    let path: OwnedObjectPath = bus::call(c, SYSTEMD, MANAGER, MANAGER_API, "LoadUnit", &(name,)).ok()?;
    let text = |key| bus::property::<String>(c, SYSTEMD, path.as_str(), UNIT_API, key).ok();
    let loaded = text("LoadState")?;
    if loaded == "not-found" {
        return Some(ServiceState { enabled: false, active: "absent".into(), invocation: None, unit_file: String::new() });
    }
    let enabled = text("UnitFileState")?;
    let active = text("ActiveState")?;
    let invocation = if active == "active" {
        bus::property::<Vec<u8>>(c, SYSTEMD, path.as_str(), UNIT_API, "InvocationID")
            .ok()
            .filter(|bytes| bytes.len() == 16 && bytes.iter().any(|b| *b != 0))
            .map(|bytes| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
    } else {
        None
    };
    Some(ServiceState { enabled: loaded == "loaded" && matches!(enabled.as_str(), "enabled" | "enabled-runtime"), active, invocation, unit_file: text("FragmentPath")? })
}

fn restorable(c: &Connection, service: &ServiceState) -> bool {
    service.enabled
        && !service.unit_file.is_empty()
        && matches!(service.active.as_str(), "inactive" | "failed")
        && OTHER.iter().all(|name| unit(c, name).is_some_and(|other| !other.enabled && matches!(other.active.as_str(), "inactive" | "failed" | "absent")))
}

fn service_problem(c: &Connection) -> Option<Problem> {
    let dbus = zbus::blocking::fdo::DBusProxy::new(c).ok()?;
    if dbus.name_has_owner(zbus::names::BusName::try_from(network::DEST).ok()?).ok()? {
        return None;
    }
    let unit = unit(c, UNIT);
    let expected = unit.as_ref().is_some_and(|s| restorable(c, s));
    if unit.is_some() && !expected {
        return None;
    }
    let id = fingerprint(&[UNIT]);
    let boot = evidence::boot();
    let sign = unit.as_ref().map(|s| s.unit_file.as_str()).unwrap_or_default();
    let incident = fingerprint(&[&id, boot.as_deref().unwrap_or(""), sign]);
    Some(Problem {
        id,
        incident,
        issue: Issue::ManagerUnavailable,
        confidence: if expected { Confidence::Confirmed } else { Confidence::Uncertain },
        current: true,
        local: None,
        peer: None,
        address: None,
        conflict_mac: None,
        times_ms: Vec::new(),
        dhcp: false,
        action: (expected && boot.is_some()).then_some(Action::StartManager),
    })
}

pub(super) fn unavailable() -> Health {
    let mut view = Health::default();
    if let Ok(c) = connection()
        && let Some(problem) = service_problem(&c)
    {
        view.problems.push(problem);
    }
    view
}

fn change(c: &Connection, start: bool) -> Result<(), String> {
    let method = if start { "StartUnit" } else { "StopUnit" };
    let job: OwnedObjectPath = bus::call(c, SYSTEMD, MANAGER, MANAGER_API, method, &(UNIT, "fail")).map_err(|_| FAILED)?;
    // Only this explicit user step waits for a job. There is no idle
    // watcher or retry that can start or stop a service later.
    let end = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let running: crate::Result<zvariant::OwnedValue> = bus::call(c, SYSTEMD, job.as_str(), "org.freedesktop.DBus.Properties", "Get", &("org.freedesktop.systemd1.Job", "State"));
        if running.is_err() {
            return Ok(());
        }
        if std::time::Instant::now() >= end {
            return Err(FAILED.to_owned());
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

pub fn start_manager(request: &Request) -> Result<Started, String> {
    let c = connection()?;
    let boot = evidence::boot().ok_or(WRONG)?;
    if request.action != Action::StartManager || service_problem(&c).and_then(|p| p.request()).as_ref() != Some(request) {
        return Err(WRONG.into());
    }
    change(&c, true)?;
    let invocation = unit(&c, UNIT).and_then(|s| s.invocation).ok_or(FAILED)?;
    let record = Started { boot, invocation };
    if manager(&c).is_none() {
        if same_service(&c, &record) && absent(&c) && undo_manager(&record).is_ok() {
            return Err("NetworkManager started but did not respond. Doctor stopped it again.".into());
        }
        return Err("NetworkManager did not respond. Check the service before continuing.".into());
    }
    Ok(record)
}

fn absent(c: &Connection) -> bool {
    zbus::blocking::fdo::DBusProxy::new(c).ok().and_then(|dbus| dbus.name_has_owner(zbus::names::BusName::try_from(network::DEST).ok()?).ok()) == Some(false)
}

fn same_service(c: &Connection, recorded: &Started) -> bool {
    evidence::boot().as_ref() == Some(&recorded.boot) && unit(c, UNIT).is_some_and(|s| s.enabled && s.invocation.as_ref() == Some(&recorded.invocation))
}

pub fn manager_unchanged(record: &Started) -> bool {
    connection().is_ok_and(|c| same_service(&c, record))
}

pub fn undo_manager(record: &Started) -> Result<(), String> {
    let c = connection()?;
    if !same_service(&c, record) {
        return Err(WRONG.into());
    }
    change(&c, false)?;
    if unit(&c, UNIT).is_some_and(|s| s.active == "inactive") && absent(&c) { Ok(()) } else { Err(FAILED.into()) }
}

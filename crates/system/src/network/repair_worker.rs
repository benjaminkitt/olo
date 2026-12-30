//! Follow IPv4 changes that can leave Ethernet without its DHCP routes.
//! The tray reports only its first wired adapter and a route can change
//! without changing that adapter's displayed address or gateway.

use super::{
    ACTIVE, DEST, DEVICE, DHCP4, IP4, Links, NM, NM_PATH, Result, WIRED,
    repair::{self, Candidate, Outcome},
};
use futures_lite::{StreamExt, future};
use std::{
    collections::HashMap,
    sync::OnceLock,
    time::{Duration, Instant},
};
use zbus::{MatchRule, Message, message::Type};
use zvariant::OwnedValue;

const BUS: &str = "org.freedesktop.DBus";
const BURST: Duration = Duration::from_millis(100);
const DELAYS: [u64; 5] = [5, 15, 45, 135, 300];
const HEALTHY: Duration = Duration::from_secs(60);

/// Dropping the last sender ends the subscription.
pub struct Watch {
    wake: async_channel::Sender<()>,
}

impl Watch {
    /// Deskbar already has a verified link update. The device signals
    /// below cover sign-in changes on every adapter.
    pub fn links(&self, before: &Links, now: &Links) {
        let relevant = match (&before.wired, &now.wired) {
            (None, None) => false,
            (Some(a), Some(b)) => a.path != b.path || a.interface != b.interface || a.state != b.state || a.connection != b.connection || a.addresses != b.addresses || a.gateway != b.gateway,
            _ => true,
        };
        if relevant {
            let _ = self.wake.try_send(());
        }
    }
}

/// Notify a reader once after subscribing and then once per burst of
/// relevant NetworkManager signals. This subscription makes no repairs.
pub fn watch(changed: impl Fn() + Send + 'static) -> Result<Watch> {
    spawn(move |_, _| {
        changed();
        None
    })
}

fn here() -> bool {
    !cfg!(test) && !super::health::private_session() && std::env::var_os("OLO_NM_BUS").is_none() && crate::env::at_the_computer()
}

/// Start once for the lifetime of the real desktop's Deskbar. NetworkManager
/// may start after the tray and its initial link read.
pub fn start() -> Option<&'static Watch> {
    static WORKER: OnceLock<Option<Watch>> = OnceLock::new();
    if !here() {
        return None;
    }
    WORKER
        .get_or_init(|| {
            let mut schedule = Schedule::default();
            spawn(move |running, permissions_changed| {
                if !running || !here() {
                    schedule = Schedule::default();
                    return None;
                }
                if permissions_changed {
                    schedule.permissions_changed();
                }
                schedule.scan(Instant::now, repair::candidates(), |candidate| if here() { repair::attempt(candidate, true) } else { Ok(Outcome::Obsolete) })
            })
            .map_err(|e| tracing::warn!("could not start Ethernet repair: {e}"))
            .ok()
        })
        .as_ref()
}

fn spawn(check: impl FnMut(bool, bool) -> Option<Instant> + Send + 'static) -> Result<Watch> {
    let (wake, hints) = async_channel::bounded(1);
    std::thread::Builder::new().name("ethernet-routes".into()).spawn(move || {
        if let Err(e) = follow(hints, check) {
            tracing::warn!("could not follow Ethernet routes: {e}");
        }
    })?;
    Ok(Watch { wake })
}

enum Event {
    Changed,
    Owner(bool),
    Permissions,
    Ignore,
}

fn signal(msg: &Message) -> Event {
    let h = msg.header();
    if msg.message_type() != Type::Signal {
        return Event::Ignore;
    }
    match h.member().map(|m| m.as_str()) {
        Some("NameOwnerChanged") if h.sender().is_some_and(|s| s.as_str() == BUS) => {
            if let Ok((name, _, new)) = msg.body().deserialize::<(String, String, String)>()
                && name == DEST
            {
                return Event::Owner(!new.is_empty());
            }
        }
        Some("CheckPermissions") if h.interface().is_some_and(|i| i.as_str() == NM) && h.path().is_some_and(|p| p.as_str() == NM_PATH) => return Event::Permissions,
        Some("DeviceAdded" | "DeviceRemoved" | "StateChanged") => return Event::Changed,
        Some("PropertiesChanged") => {
            let Ok((iface, values, invalid)) = msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>() else { return Event::Ignore };
            let wanted: &[&str] = match iface.as_str() {
                NM => &["Devices", "ActiveConnections", "PrimaryConnection", "PrimaryConnectionType", "NetworkingEnabled", "Startup"],
                DEVICE => &["ActiveConnection", "Ip4Config", "Dhcp4Config", "Ip4Connectivity", "Ip6Connectivity", "DeviceType", "Interface", "IpInterface", "Managed", "State", "StateReason"],
                WIRED => &["Carrier"],
                ACTIVE => &["State", "StateFlags", "Connection", "Type", "Uuid", "Devices", "Ip4Config", "Dhcp4Config", "Default"],
                IP4 => &["Addresses", "AddressData", "Routes", "RouteData", "Gateway"],
                DHCP4 => &["Options"],
                _ => &[],
            };
            if values.keys().chain(&invalid).any(|name| wanted.contains(&name.as_str())) {
                return Event::Changed;
            }
        }
        _ => {}
    }
    Event::Ignore
}

fn follow(hints: async_channel::Receiver<()>, mut check: impl FnMut(bool, bool) -> Option<Instant>) -> Result<()> {
    let conn = super::nm_bus()?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
    // Subscribe before reading. Filter at the bus so nearby access points
    // coming and going never wake this thread.
    let mut messages = zbus::MessageStream::from(conn.inner());
    dbus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(BUS)?.interface(BUS)?.member("NameOwnerChanged")?.arg(0, DEST)?.build())?;
    for iface in [DEVICE, WIRED, ACTIVE, DHCP4, IP4, NM] {
        dbus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(DEST)?.interface("org.freedesktop.DBus.Properties")?.member("PropertiesChanged")?.arg(0, iface)?.build())?;
    }
    for member in ["DeviceAdded", "DeviceRemoved", "CheckPermissions"] {
        dbus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(DEST)?.path(NM_PATH)?.interface(NM)?.member(member)?.build())?;
    }
    dbus.add_match_rule(MatchRule::builder().msg_type(Type::Signal).sender(DEST)?.interface(DEVICE)?.member("StateChanged")?.build())?;
    let mut running = dbus.name_has_owner(zbus::names::BusName::try_from(DEST).map_err(zbus::Error::from)?)?;
    let mut due = Some(Instant::now());
    let mut permissions_changed = false;
    while !hints.is_closed() {
        if due.is_some_and(|at| at <= Instant::now()) {
            due = check(running, std::mem::take(&mut permissions_changed));
            continue;
        }
        let timeout = async {
            match due {
                Some(at) => {
                    async_io::Timer::at(at).await;
                    Ok(Event::Ignore)
                }
                None => std::future::pending().await,
            }
        };
        let hint = async {
            let _ = hints.recv().await;
            Ok(Event::Changed)
        };
        let message = async {
            let msg = messages.next().await.ok_or_else(|| zbus::Error::Failure("the system bus closed".into()))??;
            Ok::<_, zbus::Error>(signal(&msg))
        };
        match future::block_on(future::or(timeout, future::or(hint, message)))? {
            Event::Ignore => continue,
            Event::Owner(active) => running = active,
            Event::Permissions => permissions_changed = true,
            Event::Changed => {}
        }
        // Set one deadline per burst. Even a continuous stream of signals
        // cannot move a retry or a pending read into the future.
        let after = Instant::now() + BURST;
        due = Some(due.map_or(after, |d| d.min(after)));
    }
    Ok(())
}

#[derive(Default)]
struct Schedule {
    devices: Vec<Retry>,
    failures: usize,
}

#[derive(Clone, Copy)]
enum Next {
    At(Instant),
    NewTarget(Instant),
    PermissionChange,
}

struct Retry {
    target: Candidate,
    step: usize,
    next: Next,
    clear_since: Option<Instant>,
}

impl Schedule {
    /// Only a fresh, eligible snapshot can put these links back on the
    /// schedule. The usual grace period coalesces further policy changes.
    fn permissions_changed(&mut self) {
        self.devices.retain(|r| !matches!(r.next, Next::PermissionChange));
    }

    /// Every deadline starts with a fresh snapshot. A successful Reapply
    /// only confirms submission. Check again even if it sent no signal.
    fn scan(&mut self, now: impl Fn() -> Instant, snapshot: Result<Vec<Candidate>>, mut attempt: impl FnMut(&Candidate) -> Result<Outcome>) -> Option<Instant> {
        let at = now();
        let mut missing = match snapshot {
            Ok(current) => current,
            Err(e) => {
                tracing::debug!("could not check Ethernet routes: {e}");
                let delay = DELAYS.get(self.failures).copied().or_else(|| self.devices.iter().any(|r| r.clear_since.is_none() && matches!(r.next, Next::At(_))).then_some(DELAYS[DELAYS.len() - 1]))?;
                self.failures = (self.failures + 1).min(DELAYS.len());
                return Some(at + Duration::from_secs(delay));
            }
        };
        self.failures = 0;
        let grace = at + Duration::from_secs(DELAYS[0]);
        self.devices.retain_mut(|retry| {
            // Remember a recent recovery without setting an idle timer.
            // A brief return of the route cannot restart the retry series.
            if retry.clear_since.is_some_and(|since| at.duration_since(since) >= HEALTHY) {
                return false;
            }
            let Some(index) = missing.iter().position(|c| c.device == retry.target.device) else {
                retry.clear_since.get_or_insert(at);
                return retry.step != 0 && !matches!(retry.next, Next::NewTarget(_));
            };
            // A renewed lease or applied version invalidates an obsolete
            // attempt. Ordinary changes never shorten a running backoff.
            if !retry.target.same_activation(&missing[index]) || (matches!(retry.next, Next::NewTarget(_)) && retry.target != missing[index]) {
                return false;
            }
            retry.target = missing.swap_remove(index);
            if retry.clear_since.take().is_some()
                && let Next::At(next) = &mut retry.next
            {
                *next = (*next).max(grace);
            }
            true
        });
        self.devices.extend(missing.into_iter().map(|target| Retry { target, step: 0, next: Next::At(grace), clear_since: None }));
        let mut wake = None;
        for retry in self.devices.iter_mut().filter(|r| r.clear_since.is_none()) {
            if let Next::NewTarget(verify) = retry.next
                && verify > at
            {
                // A signal with the old snapshot cannot cancel the scheduled read.
                wake = Some(wake.map_or(verify, |w: Instant| w.min(verify)));
            }
            let Next::At(mut next) = retry.next else { continue };
            if next <= at {
                let result = attempt(&retry.target);
                let finished = now();
                retry.step = (retry.step + 1).min(DELAYS.len() - 1);
                next = finished + Duration::from_secs(DELAYS[retry.step]);
                match result {
                    Ok(Outcome::Blocked) => {
                        retry.next = Next::PermissionChange;
                        continue;
                    }
                    Ok(outcome) => {
                        // A lease can change during revalidation without
                        // another signal. Read once, even on a stale version.
                        let verify = finished + Duration::from_secs(1);
                        wake = Some(wake.map_or(verify, |w: Instant| w.min(verify)));
                        if outcome == Outcome::Obsolete {
                            retry.next = Next::NewTarget(verify);
                            continue;
                        }
                    }
                    Err(e) => tracing::debug!(interface = %retry.target.interface, "could not reapply Ethernet: {e}"),
                }
                retry.next = Next::At(next);
            }
            wake = Some(wake.map_or(next, |w| w.min(next)));
        }
        wake
    }
}

#[cfg(test)]
mod tests {
    use super::{repair::fixture, *};

    fn tick(schedule: &mut Schedule, start: Instant, second: u64, missing: Vec<Candidate>, attempt: impl FnMut(&Candidate) -> Result<Outcome>) -> Option<u64> {
        let now = start + Duration::from_secs(second);
        schedule.scan(|| now, Ok(missing), attempt).map(|at| at.duration_since(start).as_secs())
    }

    fn no_repair(_: &Candidate) -> Result<Outcome> {
        panic!("reapplied a healthy, obsolete or waiting connection")
    }

    #[test]
    fn reapply_verifies_the_result_and_its_own_signals_never_shorten_the_delay() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let missing = |version| vec![fixture("en1", "active1", version)];
        assert_eq!(tick(&mut schedule, start, 0, missing(0), no_repair), Some(5));
        let mut calls = Vec::new();
        for (at, next) in [(5, 20), (20, 65), (65, 200), (200, 500), (500, 800)] {
            assert_eq!(tick(&mut schedule, start, at - 1, missing(at - 1), no_repair), Some(at));
            let verify = tick(&mut schedule, start, at, missing(at), |target| {
                assert_eq!(*target, fixture("en1", "active1", at));
                calls.push(at);
                Ok(Outcome::Submitted)
            });
            assert_eq!(verify, Some(at + 1));
            assert_eq!(tick(&mut schedule, start, at + 1, missing(at + 1), no_repair), Some(next));
        }
        assert_eq!(calls, [5, 20, 65, 200, 500]);
        assert_eq!(tick(&mut schedule, start, 502, vec![], no_repair), None);
        assert_eq!(tick(&mut schedule, start, 503, missing(503), no_repair), Some(800));
        assert_eq!(tick(&mut schedule, start, 504, vec![], no_repair), None);
        assert_eq!(tick(&mut schedule, start, 564, missing(564), no_repair), Some(569));
    }

    #[test]
    fn each_activation_has_its_own_grace_period_and_a_disconnect_cancels_it() {
        let start = Instant::now();
        let mut schedule = Schedule::default();
        let a = fixture("en1", "active1", 1);
        let b = fixture("en2", "active2", 1);
        assert_eq!(tick(&mut schedule, start, 0, vec![], no_repair), None);
        assert_eq!(tick(&mut schedule, start, 1, vec![a.clone()], no_repair), Some(6));
        assert_eq!(tick(&mut schedule, start, 2, vec![a.clone(), b.clone()], no_repair), Some(6));
        assert_eq!(tick(&mut schedule, start, 6, vec![b.clone()], no_repair), Some(7));
        let blocked = tick(&mut schedule, start, 7, vec![b.clone()], |target| {
            assert_eq!(*target, b);
            Ok(Outcome::Blocked)
        });
        assert_eq!(blocked, None);
        assert_eq!(tick(&mut schedule, start, 8, vec![b.clone(), a.clone()], no_repair), Some(13));
        let stale = tick(&mut schedule, start, 13, vec![a.clone(), b.clone()], |target| {
            assert_eq!(*target, a);
            Ok(Outcome::Obsolete)
        });
        assert_eq!(stale, Some(14));
        assert_eq!(tick(&mut schedule, start, 14, vec![a.clone(), b.clone()], no_repair), None);
        assert_eq!(tick(&mut schedule, start, 500, vec![a, b], no_repair), None);
        assert_eq!(tick(&mut schedule, start, 501, vec![fixture("en2", "new", 1)], no_repair), Some(506));
        assert_eq!(tick(&mut schedule, start, 502, vec![], no_repair), None);
    }

    #[test]
    fn a_changed_target_and_a_permission_change_wake_only_their_own_links() {
        let start = Instant::now();
        let mut schedule = Schedule::default();
        let both = |version| vec![fixture("en1", "a", version), fixture("en2", "b", version)];
        assert_eq!(tick(&mut schedule, start, 0, both(1), no_repair), Some(5));
        let refresh = tick(&mut schedule, start, 5, both(1), |target| Ok(if target.device == "en1" { Outcome::Obsolete } else { Outcome::Blocked }));
        assert_eq!(refresh, Some(6));
        assert_eq!(tick(&mut schedule, start, 5, both(1), no_repair), Some(6));
        // No network signal follows the version change during the attempt.
        assert_eq!(tick(&mut schedule, start, 6, both(2), no_repair), Some(11));
        let stale = tick(&mut schedule, start, 11, both(2), |target| {
            assert_eq!(*target, fixture("en1", "a", 2));
            Ok(Outcome::Obsolete)
        });
        assert_eq!(stale, Some(12));
        assert_eq!(tick(&mut schedule, start, 12, both(2), no_repair), None);
        schedule.permissions_changed();
        assert_eq!(tick(&mut schedule, start, 13, both(2), no_repair), Some(18));
        schedule.permissions_changed();
        assert_eq!(tick(&mut schedule, start, 14, both(2), no_repair), Some(18));
        let blocked = tick(&mut schedule, start, 18, both(2), |target| {
            assert_eq!(*target, fixture("en2", "b", 2));
            Ok(Outcome::Blocked)
        });
        assert_eq!(blocked, None);
        assert_eq!(tick(&mut schedule, start, 30, both(2), no_repair), None);
        schedule.permissions_changed();
        assert_eq!(tick(&mut schedule, start, 31, vec![], no_repair), None);
    }

    #[test]
    fn a_failed_read_cannot_reapply_an_old_target_or_leave_a_busy_deadline() {
        let start = Instant::now();
        let mut schedule = Schedule::default();
        let missing = || vec![fixture("en1", "active1", 1)];
        let failure = || zbus::Error::Failure("unavailable".into());
        assert_eq!(tick(&mut schedule, start, 0, missing(), no_repair), Some(5));
        let later = schedule.scan(|| start + Duration::from_secs(5), Err(failure()), no_repair);
        assert_eq!(later, Some(start + Duration::from_secs(10)));
        assert_eq!(tick(&mut schedule, start, 10, missing(), |_| Err(failure())), Some(25));
        assert_eq!(tick(&mut schedule, start, 25, vec![], no_repair), None);
        let mut now = start + Duration::from_secs(26);
        for _ in DELAYS {
            let next = schedule.scan(|| now, Err(failure()), no_repair).unwrap();
            assert!(next > now);
            now = next;
        }
        assert_eq!(schedule.scan(|| now, Err(failure()), no_repair), None);
    }
}

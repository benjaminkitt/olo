//! NetworkManager diagnoses shared by Network, Deskbar and Olo Doctor.
//!
//! A second adapter on the same LAN is normal. A repair needs a current
//! fault, a conflict tied to this activation and a verified answering
//! adapter. Configuration and history are evidence, never instructions.

use super::history::{Coverage, Event, EventKind, History};
use super::observed::{Family, Observation};
use crate::netconf::NetConf;
use sha2::{Digest as _, Sha256};
use std::{net::Ipv4Addr, path::Path};

mod actions;
mod evidence;
mod routes;
pub(super) use routes::Watch as RouteWatch;
#[cfg(test)]
mod tests;
use super::{Kind, observed::ObservedDevice};
pub use crate::doctor_ignored::{contains as ignored, path as ignore_path};
use crate::netconf::Service;
pub use actions::{manager_unchanged, renew, renew_while, start_manager, undo_manager};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Health {
    pub devices: Vec<ObservedDevice>,
    pub primary: Option<String>, // the exact Device.path
    pub order: Vec<Service>,
    pub problems: Vec<Problem>, // in priority order
    pub connectivity: Option<u32>,
    pub complex: bool,
    pub available: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Adapter {
    Ethernet,
    Wifi,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub adapter: Adapter,
    pub interface: String,
    pub ifindex: u32, // zero if unknown
    pub path: String, // D-Bus device path
    pub current_mac: Option<String>,
    pub permanent_mac: Option<String>,
    pub addresses: Vec<String>,
    pub gateway: Option<String>,
    pub metric: Option<u32>,
    pub arp_ignore: Option<u8>,   // effective
    pub arp_announce: Option<u8>, // effective
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Issue {
    SelfConflict,
    Duplicate,
    Conflict,
    NoAddress,
    MissingRoute,
    Dns,
    RepeatedLoss,
    Limited,
    ManagerUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Confidence {
    Confirmed,
    Likely,
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    LimitArp,
    Renew,
    StartManager,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub incident: String,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub id: String,       // network- + 24 lowercase hexadecimal characters, stable per kind and adapter
    pub incident: String, // opaque ID, stable across signal bursts and fallback
    pub issue: Issue,
    pub confidence: Confidence,
    pub current: bool,             // false for resolved but recurring route losses
    pub local: Option<Endpoint>,   // affected, None only for ManagerUnavailable
    pub peer: Option<Endpoint>,    // answering local endpoint if known
    pub address: Option<Ipv4Addr>, // conflicting address or missing route's lease
    pub conflict_mac: Option<String>,
    pub times_ms: Vec<u64>, // oldest first, Unix time in milliseconds
    pub dhcp: bool,
    pub action: Option<Action>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    pub boot: String,
    pub invocation: String,
}

impl Health {
    pub fn device(&self, path: &str) -> Option<&ObservedDevice> {
        self.devices.iter().find(|d| d.device.path == path)
    }

    pub fn primary_kind(&self) -> Option<Kind> {
        let kind = self.device(self.primary.as_deref()?)?.device.kind;
        (kind != Kind::Other).then_some(kind)
    }

    pub fn problem(&self, path: &str) -> Option<&Problem> {
        self.problems.iter().find(|p| p.current && p.local.as_ref().is_some_and(|l| l.path == path))
    }

    pub fn service_problem(&self, kind: Kind) -> Option<&Problem> {
        // If several adapters have the same kind, avoid describing a
        // healthy primary as failed because another adapter has a fault.
        if self.primary_kind() == Some(kind) {
            return self.problem(self.primary.as_deref()?);
        }
        self.problems.iter().find(|p| p.current && p.local.as_ref().is_some_and(|d| d.adapter.kind() == kind))
    }

    /// The other service actually carrying IPv4 after the preferred one
    /// lost its default route. A second active adapter of either kind
    /// makes that explanation ambiguous.
    pub fn using_instead(&self, problem: &Problem) -> Option<Service> {
        let local = problem.local.as_ref()?;
        let lost = self.device(&local.path)?;
        let main = self.device(self.primary.as_deref()?)?;
        let preferred = *self.order.first()?;
        let active = self.order.iter().copied().find(|s| s.kind() == main.device.kind)?;
        if !self.available
            || self.complex
            || self.connectivity != Some(4)
            || preferred == active
            || preferred.kind() != lost.device.kind
            || self.problem(&local.path) != Some(problem)
            || self.problem(&main.device.path).is_some()
        {
            return None;
        }
        for link in [lost, main] {
            if !profile_ok(link) || self.devices.iter().filter(|d| d.device.kind == link.device.kind && d.device.connected()).count() != 1 {
                return None;
            }
        }
        (expected_v4(&lost.v4)
            && lost.v4.default == Some(false)
            && matches!(lost.v4.connectivity, Some(1 | 3))
            && lost.v6.default == Some(false)
            && lost.v6.connectivity != Some(4)
            && main.v4.default == Some(true)
            && main.v4.connectivity == Some(4))
        .then_some(active)
    }

    pub fn fallback(&self, path: &str) -> bool {
        let Some(link) = self.device(path) else { return false };
        let Some(main) = self.primary.as_deref().and_then(|p| self.device(p)) else { return false };
        !self.complex
            && !main.complex
            && !link.complex
            && main.device.path != path
            && self.order.first().is_some_and(|s| s.kind() == main.device.kind)
            && main.device.kind != link.device.kind
            && main.device.connected()
            && link.device.connected()
            && fallback_routes(main, link)
            && self.problem(path).is_none()
            && self.problem(&main.device.path).is_none()
    }

    /// Unknown if the same hardware and current connection cannot be identified.
    pub fn recovered(&self, previous: &Endpoint) -> Option<bool> {
        let identity = mac(previous.permanent_mac.as_deref()?)?;
        let mut matches = self.devices.iter().filter(|d| d.device.kind == previous.adapter.kind() && d.permanent_mac.as_deref().and_then(mac) == Some(identity));
        let link = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        if !link.device.connected() {
            return Some(false);
        }
        if self.problem(&link.device.path).is_some() {
            return Some(false);
        }
        // An IPv6 route cannot establish that a lost IPv4 route came back.
        let family = &link.v4;
        match (family.default, family.connectivity) {
            (Some(false), _) | (_, Some(1..=3)) => Some(false),
            (Some(true), Some(4)) => Some(true),
            _ => None,
        }
    }
}

impl Adapter {
    pub fn kind(self) -> Kind {
        match self {
            Self::Wifi => Kind::Wifi,
            Self::Ethernet => Kind::Ethernet,
        }
    }
}

impl Problem {
    pub fn request(&self) -> Option<Request> {
        Some(Request { id: self.id.clone(), incident: self.incident.clone(), action: self.action? })
    }
}

pub use olo_protocol::doctor::network_id as valid_id;

// Opaque finding names keep interface addresses out of command lines.
// Lengths separate names even when they contain punctuation.
fn fingerprint(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for p in parts {
        digest.update((p.len() as u64).to_le_bytes());
        digest.update(p.as_bytes());
    }
    use std::fmt::Write as _;
    let mut key = String::from("network-");
    for byte in &digest.finalize()[..12] {
        let _ = write!(&mut key, "{byte:02x}");
    }
    key
}

fn mac(text: &str) -> Option<[u8; 6]> {
    let mut bytes = [0; 6];
    let mut iter = text.split(':');
    for b in &mut bytes {
        let part = iter.next()?;
        if part.len() != 2 || !part.bytes().all(|x| x.is_ascii_hexdigit()) {
            return None;
        }
        *b = u8::from_str_radix(part, 16).ok()?;
    }
    (iter.next().is_none() && bytes != [0; 6] && bytes[0] & 1 == 0).then_some(bytes)
}

// A secondary link may carry all IPv4 traffic while the primary
// carries IPv6, or the other way around. Only call it a fallback if
// the primary covers every family routed through the secondary.
fn fallback_routes(main: &ObservedDevice, link: &ObservedDevice) -> bool {
    let usable = |f: &Family| f.default == Some(true) && f.never_default != Some(true) && f.policy_routing != Some(true) && f.connectivity == Some(4);
    let mut ready = false;
    for (primary, secondary) in [(&main.v4, &link.v4), (&main.v6, &link.v6)] {
        if secondary.default == Some(true) {
            if !usable(primary) {
                return false;
            }
            ready |= usable(secondary);
        }
    }
    ready
}

fn physical(d: &ObservedDevice) -> bool {
    d.physical == Some(true) && d.managed == Some(true) && !d.complex && matches!(d.device.kind, Kind::Wifi | Kind::Ethernet)
}

// Disabled or intentionally local-only profiles have no obligation to
// supply a default route. Unknown settings are insufficient for repair.
fn ordinary(f: &Family) -> bool {
    f.never_default == Some(false) && f.ignore_auto_routes == Some(false) && f.policy_routing == Some(false) && matches!(f.route_table, None | Some(0 | 254))
}

fn expected_v4(f: &Family) -> bool {
    if !ordinary(f) {
        return false;
    }
    let router = |v: &str| v.parse::<Ipv4Addr>().is_ok_and(|n| !n.is_unspecified() && !n.is_multicast());
    match f.method.as_deref() {
        Some("auto") => f.dhcp == Some(true) && f.lease_router.as_deref().is_some_and(router),
        Some("manual") => f.gateway.as_deref().is_some_and(router),
        _ => false,
    }
}

fn address(s: &str) -> Option<Ipv4Addr> {
    s.split('/').next()?.parse().ok()
}

fn assigned(f: &Family, ip: Ipv4Addr) -> bool {
    f.addresses.iter().any(|s| address(s) == Some(ip)) || f.dhcp == Some(true) && f.lease_address.as_deref().and_then(address) == Some(ip)
}

fn covers(network: &str, ip: Ipv4Addr) -> bool {
    let Some((host, prefix)) = network.split_once('/') else { return false };
    let (Ok(base), Ok(bits @ 1..=32)) = (host.parse::<Ipv4Addr>(), prefix.parse::<u32>()) else { return false };
    let mask = u32::MAX << (32 - bits);
    u32::from(base) & mask == u32::from(ip) & mask
}

fn same_lan(d: &ObservedDevice, other: &ObservedDevice, target: Ipv4Addr) -> bool {
    assigned(&d.v4, target)
        && other
            .v4
            .addresses
            .iter()
            .any(|subnet| covers(subnet, target) && address(subnet).is_some_and(|peer| peer != target && d.v4.addresses.iter().any(|own| address(own) == Some(target) && covers(own, peer))))
}

pub fn private_session() -> bool {
    ["OLO_NET_ROOT", "OLO_NM_BUS", "OLO_SCREEN", "OLO_TEST_DESKTOP"].iter().any(|k| std::env::var_os(k).is_some_and(|s| !s.is_empty()))
        || std::env::var_os("OLO_HEADLESS_RENDERER").is_some_and(|s| s == "software")
}

const MINUTE_US: u64 = 60_000_000;
const INCIDENT_WINDOW: u64 = 30 * MINUTE_US;
const DNS_WINDOW: u64 = 5 * MINUTE_US;

struct Readings {
    endpoints: Vec<Option<Endpoint>>,
    history: History,
    losses: Vec<routes::Loss>,
    now: u64,
    boot: String,
    order: Vec<Service>,
}

fn adapter(kind: Kind) -> Option<Adapter> {
    match kind {
        Kind::Wifi => Some(Adapter::Wifi),
        Kind::Ethernet => Some(Adapter::Ethernet),
        Kind::Other => None,
    }
}

// NM logs the profile UUID at the start of activation. Later messages
// (including DHCP and DNS) can carry only the interface name. An isolated
// success after a gap starts a new interval, even for the same UUID.
fn current_events<'a>(d: &'a ObservedDevice, input: &'a Readings) -> impl DoubleEndedIterator<Item = &'a Event> {
    let interface = &d.device.interface;
    let mut start = 0;
    let mut starting = false;
    let mut compatible = true;
    for (i, e) in input.history.events.iter().enumerate().filter(|(_, e)| e.interface == *interface) {
        match e.kind {
            EventKind::Activating => {
                start = i;
                starting = true;
                compatible = e.profile == d.uuid;
            }
            EventKind::Disconnected => {
                start = i + 1;
                starting = false;
                compatible = false;
            }
            EventKind::Activated => {
                if !starting {
                    start = i;
                    compatible = true;
                }
                starting = false;
                compatible &= e.profile.is_none() || e.profile == d.uuid;
            }
            _ => {}
        }
    }
    input.history.events[start..].iter().filter(move |e| {
        compatible && e.interface == *interface && e.profile.as_ref().is_none_or(|id| Some(id) == d.uuid.as_ref()) && e.monotonic_us <= input.now && input.now - e.monotonic_us <= 24 * 60 * MINUTE_US
    })
}

// A UUID identifies a profile, not an activation. A responding adapter
// must already have been up. The affected adapter can encounter a
// conflict while checking an address before activation finishes.
fn witnessed(d: &ObservedDevice, input: &Readings, event: &Event, peer: bool) -> bool {
    if !d.device.connected() || d.active.is_none() || d.uuid.is_none() || input.history.coverage != Coverage::Recent {
        return false;
    }
    let mut matched = false;
    let mut up = false;
    let mut observed = None;
    for e in current_events(d, input) {
        if e.monotonic_us > event.monotonic_us {
            if matches!(e.kind, EventKind::CurrentMac(_)) {
                return false;
            }
            continue;
        }
        match &e.kind {
            EventKind::Activating | EventKind::Activated => {
                matched |= e.profile.is_some();
                up |= matches!(e.kind, EventKind::Activated);
            }
            EventKind::CurrentMac(a) => observed = mac(a),
            _ => {}
        }
    }
    matched && (!peer || up) && (observed.is_none() || observed == d.current_mac.as_deref().and_then(mac))
}

fn identity(p: &Endpoint) -> bool {
    p.ifindex != 0 && p.current_mac.as_deref().and_then(mac).is_some() && p.permanent_mac.as_deref().and_then(mac).is_some()
}

fn arp_ready(p: &Endpoint) -> bool {
    matches!(p.arp_ignore, Some(1..=3 | 8)) && p.arp_announce == Some(2)
}

fn may_limit(p: &Endpoint) -> bool {
    identity(p) && matches!(p.arp_ignore, Some(0..=3 | 8)) && matches!(p.arp_announce, Some(0 | 2))
}

fn profile_ok(d: &ObservedDevice) -> bool {
    d.active.is_some() && d.profile.is_some() && d.uuid.is_some() && d.device.connected() && physical(d) && ordinary(&d.v4) && matches!(d.v4.method.as_deref(), Some("auto" | "manual"))
}

fn dhcp(d: &ObservedDevice) -> bool {
    d.v4.method.as_deref() == Some("auto")
}

fn no_address(d: &ObservedDevice) -> bool {
    d.v4.addresses_known && d.v4.addresses.is_empty() && dhcp(d)
}

struct Snapshot<'a> {
    scan: &'a Observation,
    inputs: &'a Readings,
    link: &'a ObservedDevice,
    local: &'a Endpoint,
}

impl Snapshot<'_> {
    fn report(&self, issue: Issue, confidence: Confidence, times_ms: Vec<u64>) -> Problem {
        let d = self.link;
        let local = self.local;
        let id = fingerprint(&[&format!("{issue:?}"), local.permanent_mac.as_deref().unwrap_or(&local.interface), d.uuid.as_deref().unwrap_or("")]);
        // One DHCP outage can produce many timeouts. Use the last
        // recovery on this activation so losing the first timeout from
        // the bounded history cannot trigger another alert.
        let since = if issue == Issue::NoAddress {
            current_events(d, self.inputs).rev().find(|e| matches!(e.kind, EventKind::Lease(_) | EventKind::CheckSucceeded)).map(|e| e.at_ms)
        } else {
            times_ms.last().copied()
        };
        let incident = fingerprint(&[
            &id,
            &self.inputs.boot,
            self.scan.owner.as_deref().unwrap_or(""),
            d.active.as_deref().unwrap_or(""),
            &local.ifindex.to_string(),
            &d.device.path,
            d.profile.as_deref().unwrap_or(""),
            local.current_mac.as_deref().unwrap_or(""),
            &since.unwrap_or_default().to_string(),
        ]);
        Problem { id, incident, issue, confidence, current: true, local: Some(local.clone()), peer: None, address: None, conflict_mac: None, times_ms, dhcp: dhcp(d), action: None }
    }

    fn can_change(&self) -> bool {
        !self.scan.complex
            && self.scan.owner.is_some()
            && profile_ok(self.link)
            && identity(self.local)
            && self.scan.devices.iter().all(|d| d.active.is_none() || d.device.kind == Kind::Other || !d.complex)
    }

    fn renew(&self) -> Option<Action> {
        let f = &self.link.v4;
        let leased = f.lease_address.as_deref().and_then(address);
        (self.can_change() && dhcp(self.link) && expected_v4(f) && f.addresses_known && leased.is_some_and(|ip| f.addresses.iter().any(|a| address(a) == Some(ip)))).then_some(Action::Renew)
    }

    fn conflict(&self, event: &Event, ip: Ipv4Addr, other: Option<&str>) -> Problem {
        let d = self.link;
        let mut problem = self.report(Issue::Conflict, Confidence::Uncertain, vec![event.at_ms]);
        problem.address = Some(ip);
        problem.conflict_mac = other.map(str::to_owned);
        let Some(other) = other.and_then(mac) else { return problem };
        if d.current_mac.as_deref().and_then(mac) == Some(other) || d.permanent_mac.as_deref().and_then(mac) == Some(other) {
            return problem;
        }
        let mut peers = self.scan.devices.iter().zip(&self.inputs.endpoints).filter(|(p, _)| p.device.path != d.device.path && p.current_mac.as_deref().and_then(mac) == Some(other));
        let observed_peer = peers.next();
        if peers.next().is_some() {
            return problem;
        }
        let evidenced = witnessed(d, self.inputs, event, false);
        let leased = !dhcp(d) || d.v4.lease_address.as_deref().and_then(address) == Some(ip);
        // Treat the MAC of a different local interface, even a disconnected
        // one, as a reason not to blame another computer.
        let known_local = self.scan.devices.iter().any(|p| p.permanent_mac.as_deref().and_then(mac) == Some(other));
        match observed_peer {
            Some((peer, Some(endpoint))) if evidenced && witnessed(peer, self.inputs, event, true) && physical(peer) && same_lan(d, peer, ip) && !assigned(&peer.v4, ip) => {
                problem = self.report(Issue::SelfConflict, Confidence::Confirmed, vec![event.at_ms]);
                problem.address = Some(ip);
                problem.conflict_mac.clone_from(&peer.current_mac);
                problem.peer = Some(endpoint.clone());
                problem.incident = fingerprint(&[
                    &problem.incident,
                    &ip.to_string(),
                    &endpoint.ifindex.to_string(),
                    peer.uuid.as_deref().unwrap_or(""),
                    peer.active.as_deref().unwrap_or(""),
                    endpoint.permanent_mac.as_deref().unwrap_or(""),
                    endpoint.current_mac.as_deref().unwrap_or(""),
                ]);
                if leased && expected_v4(&d.v4) && self.can_change() && profile_ok(peer) && may_limit(self.local) && may_limit(endpoint) && self.local.permanent_mac != endpoint.permanent_mac {
                    problem.action = if arp_ready(self.local) && arp_ready(endpoint) {
                        self.renew()
                    } else if endpoint.arp_ignore == Some(0) && expected_v4(&peer.v4) {
                        // The reply identifies the peer, but a subnet address
                        // alone can belong to an intentionally local network.
                        Some(Action::LimitArp)
                    } else {
                        None
                    };
                }
            }
            None if evidenced
                && !known_local
                && !self.scan.complex
                && self.scan.devices.iter().all(|p| {
                    p.device.kind == Kind::Other
                        || (p.current_mac.as_deref().and_then(mac).is_some()
                            && p.permanent_mac.as_deref().and_then(mac).is_some()
                            && (p.device.path == d.device.path || !p.device.connected() || witnessed(p, self.inputs, event, true)))
                })
                && !self.inputs.history.events.iter().any(|e| {
                    // An adapter can return to its permanent address or
                    // disappear before this read. Its old MAC is unknown.
                    matches!(&e.kind, EventKind::CurrentMac(m) if mac(m) == Some(other))
                        || e.interface != d.device.interface && e.monotonic_us >= event.monotonic_us && matches!(e.kind, EventKind::Disconnected | EventKind::CurrentMac(_))
                }) =>
            {
                problem = self.report(Issue::Duplicate, Confidence::Confirmed, vec![event.at_ms]);
                problem.address = Some(ip);
                problem.conflict_mac = match &event.kind {
                    EventKind::Conflict { peer_mac, .. } => peer_mac.clone(),
                    _ => None,
                };
                if leased {
                    problem.action = self.renew();
                }
            }
            _ => {}
        }
        problem
    }

    fn diagnose(&self) -> Option<Problem> {
        let d = self.link;
        let f = &d.v4;
        if d.physical == Some(false) || d.managed == Some(false) || d.complex {
            return None;
        }
        // NetworkManager already offers its Sign In action. A portal is
        // neither a duplicate address nor a failed DNS configuration.
        if d.behind_portal() {
            return None;
        }
        let recent = || current_events(d, self.inputs).filter(|e| self.inputs.now - e.monotonic_us <= INCIDENT_WINDOW);
        let failure = d.device.state == 120 && matches!(d.device.reason, 5 | 6 | 15..=17);
        if !d.device.connected() && !failure {
            return None;
        }
        if f.never_default == Some(true) || f.ignore_auto_routes == Some(true) || f.policy_routing == Some(true) || matches!(f.method.as_deref(), Some("disabled" | "link-local" | "shared")) {
            return None;
        }
        let missing = expected_v4(f) && f.default == Some(false);
        let limited = matches!(f.connectivity, Some(1 | 3));
        let v6_works = d.v6.default == Some(true) && d.v6.connectivity == Some(4);
        let no_address = no_address(d);
        let failed_lease = recent().rev().find(|e| matches!(e.kind, EventKind::DhcpFailed | EventKind::Lease(_) | EventKind::CheckSucceeded)).filter(|e| matches!(e.kind, EventKind::DhcpFailed));
        // Keep only the current failure. A recovered link can still have
        // an old duplicate report in the journal.
        if missing || failure || limited && (f.default == Some(false) || f.connectivity == Some(3)) {
            // The DHCP client can report the same conflict without a MAC.
            // Keep the device's first identified report, in either order.
            // Two different answers cannot justify a local repair.
            let mut conflict: Option<(&Event, Ipv4Addr, Option<&str>)> = None;
            for e in current_events(d, self.inputs).rev() {
                if matches!(e.kind, EventKind::Lease(_) | EventKind::CheckSucceeded) {
                    break;
                }
                let EventKind::Conflict { address, peer_mac } = &e.kind else { continue };
                if !(assigned(f, *address) || failure && recent().any(|a| matches!(a.kind, EventKind::Lease(ip) if ip == *address))) {
                    continue;
                }
                if self.inputs.now - e.monotonic_us > INCIDENT_WINDOW && !(missing && witnessed(d, self.inputs, e, false)) {
                    continue;
                }
                if let Some((_, ip, known)) = conflict {
                    if ip != *address || known.is_some() && peer_mac.is_none() {
                        continue;
                    }
                    if known.is_some() && known != peer_mac.as_deref() {
                        return Some(self.conflict(e, ip, None));
                    }
                }
                conflict = Some((e, *address, peer_mac.as_deref()));
            }
            if let Some((e, ip, peer)) = conflict {
                return Some(self.conflict(e, ip, peer));
            }
        }
        if failure || no_address && !v6_works && failed_lease.is_some() {
            let mut p = self.report(Issue::NoAddress, Confidence::Confirmed, failed_lease.iter().map(|e| e.at_ms).collect());
            // An explicit failed request has no lease to renew. Confirm
            // that it belongs to this activation before offering a retry.
            if no_address && f.dhcp == Some(false) && self.can_change() && failed_lease.is_some_and(|event| witnessed(d, self.inputs, event, false)) {
                p.action = Some(Action::Renew);
            }
            return Some(p);
        }
        if self.scan.complex {
            return None;
        }
        let preferred = self.inputs.order.first().is_some_and(|s| s.kind() == d.device.kind);
        let mut losses = Vec::new();
        if preferred
            && expected_v4(f)
            && let Some(id) = &d.uuid
        {
            let mut activating = false;
            let mut active = false;
            let mut last_loss = None;
            for event in self.inputs.history.events.iter().filter(|e| e.interface == d.device.interface && e.monotonic_us <= self.inputs.now && self.inputs.now - e.monotonic_us <= 24 * 60 * MINUTE_US)
            {
                if event.profile.as_ref().is_some_and(|other| other != id) {
                    active = false;
                    activating = false;
                    continue;
                }
                match event.kind {
                    EventKind::Activating => {
                        activating = event.profile.is_some();
                        active = false;
                    }
                    EventKind::Activated => {
                        active = activating || event.profile.is_some();
                        activating = false;
                    }
                    EventKind::Disconnected => {
                        activating = false;
                        active = false;
                    }
                    EventKind::RouteLost if active => {
                        // A route can disappear immediately after activation.
                        // Ignore withdrawals followed by teardown instead.
                        if self.inputs.history.events.iter().any(|e| {
                            e.interface == d.device.interface
                                && e.monotonic_us >= event.monotonic_us
                                && e.monotonic_us - event.monotonic_us < 5_000_000
                                && matches!(e.kind, EventKind::Disconnected | EventKind::Activating)
                        }) {
                            continue;
                        }
                        if last_loss.is_none_or(|at| event.monotonic_us.saturating_sub(at) > 5_000_000) {
                            losses.push(event.at_ms);
                            last_loss = Some(event.monotonic_us);
                        }
                    }
                    _ => {}
                }
            }
            if losses.len() > 6 {
                losses.drain(0..losses.len() - 6);
            }
        }
        // A private record can add context. Keep the system diagnosis,
        // finding ID and any action identical in the privileged helper.
        let recurring = losses.len() >= 2;
        if missing {
            let mut p = self.report(if recurring { Issue::RepeatedLoss } else { Issue::MissingRoute }, Confidence::Confirmed, losses);
            p.address = f.lease_address.as_deref().and_then(address);
            p.action = self.renew();
            if routes::merge(self, &mut p.times_ms) {
                p.issue = Issue::RepeatedLoss;
            }
            return Some(p);
        }
        if f.default != Some(true) || !ordinary(f) {
            return None;
        }
        if !v6_works && limited {
            if self.scan.split_dns == Some(false)
                && f.dns_known
                && !f.dns.is_empty()
                && let Some(error) = recent().rev().find(|e| matches!(e.kind, EventKind::DnsFailed | EventKind::CheckSucceeded))
                && matches!(error.kind, EventKind::DnsFailed)
                && self.inputs.now - error.monotonic_us <= DNS_WINDOW
                && witnessed(d, self.inputs, error, false)
            {
                // A failed lookup cannot identify which server failed.
                return Some(self.report(Issue::Dns, Confidence::Confirmed, vec![error.at_ms]));
            }
            if self.scan.primary_device.as_deref() == Some(&d.device.path) && f.connectivity == Some(3) {
                return Some(self.report(Issue::Limited, Confidence::Uncertain, Vec::new()));
            }
        }
        // History is secondary to a current fault. Only say the route
        // returned if NetworkManager can still see it.
        routes::merge(self, &mut losses);
        if losses.len() >= 2 {
            let mut p = self.report(Issue::RepeatedLoss, Confidence::Likely, losses);
            p.current = false;
            p.address = f.lease_address.as_deref().and_then(address);
            return Some(p);
        }
        None
    }
}

fn diagnose(mut scan: Observation, inputs: Readings) -> Health {
    let mut problems = Vec::new();
    for (link, local) in scan.devices.iter().zip(&inputs.endpoints) {
        let Some(local) = local else { continue };
        if let Some(problem) = (Snapshot { scan: &scan, inputs: &inputs, link, local }).diagnose() {
            problems.push(problem);
        }
    }
    problems.sort_by_key(|p| (!p.current, p.action.is_none(), p.confidence != Confidence::Confirmed));
    Health { primary: scan.primary_device.take(), devices: scan.devices, order: inputs.order, problems, connectivity: scan.connectivity, complex: scan.complex, available: true }
}

/// A second history request can arrive while another worker is still
/// reading. Defer repair in that interval. Older systems without readable
/// history still have NetworkManager's current link and lease evidence.
pub(super) fn for_route_repair(scan: Observation) -> Option<Health> {
    let inputs = evidence::read(&scan);
    if inputs.history.coverage == Coverage::Partial && inputs.history.events.is_empty() {
        return None;
    }
    Some(diagnose(scan, inputs))
}

pub(super) fn inspect(scan: &mut Observation) -> Health {
    inspect_watched(scan, &mut RouteWatch::default())
}

pub(super) fn inspect_watched(scan: &mut Observation, routes: &mut RouteWatch) -> Health {
    let mut inputs = evidence::read(scan);
    inputs.losses = routes.read(scan, &inputs);
    let view = Observation {
        devices: std::mem::take(&mut scan.devices),
        owner: scan.owner.take(),
        primary_device: scan.primary_device.take(),
        connectivity: scan.connectivity,
        complex: scan.complex,
        split_dns: scan.split_dns,
        ..Observation::default()
    };
    diagnose(view, inputs)
}

/// The status request already failed. Determine whether NetworkManager
/// is actually absent without reading the devices a second time.
pub fn unavailable() -> Health {
    if evidence::private_desktop_without_fixture() {
        return Health::default();
    }
    actions::unavailable()
}

/// Collect current evidence on a worker. A missing service and an
/// incomplete D-Bus read are different results.
pub fn scan() -> Health {
    if evidence::private_desktop_without_fixture() {
        return Health::default();
    }
    match super::observed::current() {
        Ok(mut observation) => inspect(&mut observation),
        Err(_) => actions::unavailable(),
    }
}

/// Re-read the current incident, action and adapter identities before
/// a user-approved operation. The request contains no device paths.
pub fn recheck(request: &Request) -> Result<Problem, String> {
    if !valid_id(&request.id) || !valid_id(&request.incident) {
        return Err("Invalid network finding.".into());
    }
    scan().problems.into_iter().find(|p| p.request().as_ref() == Some(request)).ok_or_else(|| "The connection or its diagnosis changed. Check Network again.".into())
}

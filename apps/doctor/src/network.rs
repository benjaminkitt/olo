//! Network findings share their identity and evidence with Preferences and Deskbar.
//! The displayed report is a snapshot. Only the worker can request a repair.
use crate::{
    checks::{Finding, Fix, Report, Severity},
    fix::{Inverse, Step},
    network_arp,
};
use olo_kit::{en, words};
use olo_system::network::health::{self, Action, Adapter, Confidence, Endpoint, Health, Issue, Problem, Request};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Repair {
    Apply(Request),
    RestoreArp(network_arp::Undo),
    StopManager(health::Started),
}

impl Repair {
    fn step(self) -> Step {
        Step::Network(Box::new(self))
    }

    pub(crate) fn progress(&self) -> &'static str {
        match self {
            Self::Apply(request) => match request.action {
                Action::LimitArp => en!("Updating the two adapters’ ARP settings"),
                Action::Renew => en!("Renewing the connection"),
                Action::StartManager => en!("Starting NetworkManager"),
            },
            Self::RestoreArp(_) => en!("Restoring the adapters’ previous ARP settings"),
            Self::StopManager(_) => en!("Stopping NetworkManager"),
        }
    }

    pub(crate) fn run(&self, closed: &dyn Fn() -> bool) -> Result<Inverse, String> {
        if closed() {
            return Err(en!("The network repair was canceled.").into());
        }
        // The helper rechecks the incident, device identities and current
        // settings in the operation that applies the change. An ARP repair
        // never includes a reconnect.
        let undo = match self {
            Self::Apply(request) => match request.action {
                Action::LimitArp => Some(Self::RestoreArp(network_arp::apply(request, closed)?)),
                Action::Renew => {
                    health::renew_while(request, closed)?;
                    None
                }
                Action::StartManager => Some(Self::StopManager(health::start_manager(request)?)),
            },
            Self::RestoreArp(saved) => {
                network_arp::undo(saved, closed)?;
                None
            }
            Self::StopManager(saved) => {
                health::undo_manager(saved)?;
                None
            }
        };
        Ok(Inverse { restore: undo.map(Self::step).into_iter().collect(), ..Default::default() })
    }

    /// This only decides whether to show Undo. Recheck in the helper
    /// even if nothing appeared to have changed at scan time.
    pub(crate) fn unchanged(&self) -> bool {
        match self {
            Self::RestoreArp(saved) => network_arp::unchanged(saved),
            Self::StopManager(saved) => health::manager_unchanged(saved),
            Self::Apply(_) => false,
        }
    }

    pub(crate) fn undo_line(&self) -> &'static str {
        match self {
            Self::RestoreArp(_) => en!("Undo restores only ARP settings that still match Doctor’s changes."),
            Self::StopManager(_) => en!("Undo stops NetworkManager only if this is still the service Doctor started."),
            Self::Apply(_) => "",
        }
    }

    pub(crate) fn confirmation(&self, report: &Report, id: &str) -> (&'static str, String) {
        let problem = problem(report, id);
        let adapter = || problem.and_then(|p| p.local.as_ref()).map(|d| d.interface.as_str()).unwrap_or_default();
        match self {
            Self::Apply(request) => match request.action {
                Action::LimitArp => {
                    let peer = problem.and_then(|p| p.peer.as_ref()).map(|d| d.interface.as_str()).unwrap_or_default();
                    ("Fix", olo_kit::tr!("Change the ARP settings only for {} and {}? Doctor leaves both adapters enabled and saves these settings for future connections.", adapter(), peer))
                }
                Action::Renew => ("Reconnect", olo_kit::tr!("Reconnect {} to request a new DHCP lease? This can interrupt transfers and disconnect remote sessions.", adapter())),
                Action::StartManager => ("Start", words::tr("Start NetworkManager? It may activate network connections automatically.").into()),
            },
            Self::RestoreArp(_) => {
                let mut message = words::tr("Restore the previous ARP settings? Doctor will leave later changes alone.").to_owned();
                if let Some(saved) = report.applied.get(id) {
                    message.push_str("\n\n");
                    if let Some([local, peer]) = saved.adapter_names() {
                        message.push_str(&olo_kit::tr!("Adapters at the time of repair: {} and {}", local, peer));
                        message.push('\n');
                    }
                    message.push_str(&saved.repair_time(Some(report)));
                }
                ("Undo", message)
            }
            Self::StopManager(_) => ("Stop", words::tr("Stop NetworkManager? This can interrupt transfers and disconnect remote sessions.").into()),
        }
    }

    pub(crate) fn required_flag(&self) -> Option<&'static str> {
        match self {
            Self::Apply(request) if request.action == Action::Renew => Some("--confirm-reconnect"),
            Self::StopManager(_) => Some("--confirm-disconnect"),
            _ => None,
        }
    }
}

pub(crate) fn step(steps: &[Step]) -> Option<&Repair> {
    match steps {
        [Step::Network(repair)] => Some(repair),
        _ => None,
    }
}

pub(crate) fn problem<'a>(report: &'a Report, id: &str) -> Option<&'a Problem> {
    report.network.as_ref()?.problems.iter().find(|p| p.id == id)
}

fn title(p: &Problem) -> &'static str {
    match p.issue {
        Issue::SelfConflict => match (p.local.as_ref().map(|d| d.adapter), p.peer.as_ref().map(|d| d.adapter)) {
            (Some(Adapter::Ethernet), Some(Adapter::Wifi)) => en!("Wi-Fi is interfering with Ethernet"),
            (Some(Adapter::Wifi), Some(Adapter::Ethernet)) => en!("Ethernet is interfering with Wi-Fi"),
            _ => en!("Two adapters are answering for one address"),
        },
        Issue::Duplicate | Issue::Conflict => en!("Address conflict"),
        Issue::NoAddress => en!("No IP address"),
        Issue::MissingRoute => en!("No default route"),
        Issue::Dns => en!("DNS problem"),
        Issue::RepeatedLoss => en!("Repeated connection loss"),
        Issue::Limited => en!("Limited connectivity"),
        Issue::ManagerUnavailable => en!("NetworkManager is unavailable"),
    }
}

fn label(request: &Request) -> &'static str {
    match request.action {
        Action::LimitArp => en!("Fix…"),
        Action::Renew => en!("Reconnect…"),
        Action::StartManager => en!("Start NetworkManager…"),
    }
}

fn line(window: bool, key: &'static str, args: &[&dyn std::fmt::Display]) -> String {
    if window { words::fill(words::tr(key), args) } else { words::en_with(key, args) }
}

pub(crate) fn summary(p: &Problem, window: bool) -> String {
    let local = p.local.as_ref().map(|d| d.interface.as_str()).unwrap_or_default();
    match p.issue {
        Issue::SelfConflict => {
            let peer = p.peer.as_ref().map(|d| d.interface.as_str()).unwrap_or_default();
            line(window, en!("{} answered an address check for {}. This can prevent {} from reaching its router."), &[&peer, &local, &local])
        }
        Issue::Duplicate if p.dhcp => line(window, en!("Another device is using the address assigned to {}. Reconnecting may get a different address."), &[&local]),
        Issue::Duplicate => line(window, en!("Another device is using the address configured for {}. Check the static address with your network administrator."), &[&local]),
        Issue::Conflict => line(window, en!("NetworkManager reported an address conflict on {}. Doctor couldn’t identify the other device."), &[&local]),
        Issue::NoAddress if p.dhcp => line(window, en!("{} didn’t receive an address from the DHCP server."), &[&local]),
        Issue::NoAddress => line(window, en!("{} has no usable IP address. Check its connection settings."), &[&local]),
        Issue::MissingRoute if p.dhcp => line(window, en!("{} received a DHCP lease but has no default route to the router."), &[&local]),
        Issue::MissingRoute => line(window, en!("{} has no default route. Check the router address and routes for this connection."), &[&local]),
        Issue::Dns => line(window, en!("Name lookups failed on {}. Check the DNS settings for this connection."), &[&local]),
        Issue::RepeatedLoss if !p.current => line(window, en!("{} lost its default route several times. The route is back now."), &[&local]),
        Issue::RepeatedLoss => line(window, en!("{} has lost its default route several times."), &[&local]),
        Issue::Limited => line(window, en!("NetworkManager reports limited internet access on {}."), &[&local]),
        Issue::ManagerUnavailable if p.action == Some(Action::StartManager) => line(window, en!("This computer uses NetworkManager, but the service isn’t running."), &[]),
        Issue::ManagerUnavailable => line(window, en!("Doctor couldn’t contact NetworkManager. Check which service manages this computer’s connections."), &[]),
    }
}

fn adapter(lines: &mut Vec<String>, d: &Endpoint, window: bool) {
    let kind = match d.adapter {
        Adapter::Ethernet => en!("Ethernet"),
        Adapter::Wifi => en!("Wi-Fi"),
    };
    let kind = if window { words::tr(kind) } else { kind };
    lines.push(line(window, en!("{} interface: {}"), &[&kind, &d.interface]));
    if !d.addresses.is_empty() {
        lines.push(line(window, en!("IP addresses: {}"), &[&d.addresses.join(", ")]));
    }
    if let Some(mac) = &d.current_mac {
        lines.push(line(window, en!("Current MAC address: {}"), &[mac]));
    }
    if let Some(mac) = d.permanent_mac.as_ref().filter(|mac| Some(*mac) != d.current_mac.as_ref()) {
        lines.push(line(window, en!("Permanent MAC address: {}"), &[mac]));
    }
    if let Some(gateway) = &d.gateway {
        lines.push(line(window, en!("Router: {}"), &[gateway]));
    }
    if let Some(metric) = d.metric {
        lines.push(line(window, en!("Route priority: {}"), &[&metric]));
    }
    if let Some(value) = d.arp_ignore {
        lines.push(format!("arp_ignore = {value}"));
    }
    if let Some(value) = d.arp_announce {
        lines.push(format!("arp_announce = {value}"));
    }
}

pub(crate) fn details(p: &Problem, window: bool) -> Vec<String> {
    let certainty = match p.confidence {
        Confidence::Confirmed => en!("Confirmed"),
        Confidence::Likely => en!("Likely"),
        Confidence::Uncertain => en!("Uncertain"),
    };
    let certainty = if window { words::tr(certainty) } else { certainty };
    let mut lines = vec![line(window, en!("Diagnosis: {}"), &[&certainty])];
    if p.issue == Issue::RepeatedLoss && p.dhcp {
        lines.push(line(window, en!("The DHCP lease lists a router. The route may be disappearing while the connection stays active."), &[]));
    }
    if let Some(d) = &p.local {
        adapter(&mut lines, d, window);
    }
    if let Some(address) = p.address {
        lines.push(line(window, en!("Affected address: {}"), &[&address]));
    }
    if let Some(mac) = &p.conflict_mac {
        lines.push(line(window, en!("{} answered the address check"), &[mac]));
    }
    if let Some(peer) = &p.peer {
        adapter(&mut lines, peer, window);
    }
    for when in &p.times_ms {
        let seconds = (when / 1000) as i64;
        let stamp = if window {
            use olo_kit::clock;
            let t = clock::local(seconds);
            let day = clock::written_date(t.year, (t.month + 1) as u8, t.day as u8, true, true);
            let time = clock::time_with_millis(t.hour as u32, t.minute as u32, t.second as u32, (when % 1000) as u32, clock::twenty_four_hour());
            clock::with_time(&day, &time)
        } else {
            format!("{when} ms since the Unix epoch")
        };
        lines.push(line(window, en!("NetworkManager event: {}"), &[&stamp]));
    }
    if let Some(change) = p.action {
        let plan = match change {
            Action::LimitArp => en!("Doctor will set arp_ignore to 1 and arp_announce to 2 on these two adapters. It keeps stricter settings and leaves address conflict detection on."),
            Action::Renew => en!("Doctor can reconnect this adapter to request a DHCP lease. This can interrupt transfers and remote sessions."),
            Action::StartManager => en!("Doctor can start NetworkManager for this session."),
        };
        lines.push(line(window, plan, &[]));
    }
    lines
}

/// Let clients match the finding ID to the affected interface and event
/// times without parsing English prose or exposing unrelated networks.
pub(crate) fn serialize_findings<S: serde::Serializer>(health: &Option<Box<Health>>, serializer: S) -> Result<S::Ok, S::Error> {
    health.as_deref().map(|h| h.problems.as_slice()).unwrap_or_default().serialize(serializer)
}

pub(crate) fn append(report: &mut Report, health: Health) {
    for p in &health.problems {
        if !health::valid_id(&p.id) || report.find(&p.id).is_some() {
            continue;
        }
        let fix = p.request().map(|request| Fix { label: label(&request).into(), root: true, steps: vec![Repair::Apply(request).step()] });
        let mut detail = summary(p, false);
        for row in details(p, false) {
            detail.push('\n');
            detail.push_str(&row);
        }
        report.findings.push(Finding { id: p.id.clone(), severity: if p.current { Severity::Problem } else { Severity::Advice }, title: title(p).into(), detail, fix });
    }
    report.network = Some(Box::new(health));
}

pub(crate) const HELP: &str = "Usage: olo-doctor --network ID
       olo-doctor --fix ID [--confirm-reconnect]
       olo-doctor --fix applied:ID [--confirm-disconnect]

Use --report to find the current ID. Network changes must be requested individually.
Reconnecting for a new DHCP lease requires --confirm-reconnect.
Stopping NetworkManager during Undo requires --confirm-disconnect.
Either can interrupt transfers and disconnect remote sessions.";

pub(crate) fn target(args: &[String]) -> Result<Option<String>, &'static str> {
    match args {
        [verb, id] if verb == "--network" && health::valid_id(id) => Ok(Some(id.clone())),
        [verb, ..] if verb == "--network" => Err(HELP),
        _ => Ok(None),
    }
}

pub(crate) fn arguments(args: &[String]) -> Result<(&[String], Option<&str>), &'static str> {
    let flag = |s: &String| matches!(s.as_str(), "--confirm-reconnect" | "--confirm-disconnect");
    match args {
        [id, yes] if flag(yes) && !flag(id) && !matches!(id.as_str(), "all" | "suggestions") => Ok((&args[..1], Some(yes))),
        _ if args.iter().any(flag) => Err(HELP),
        _ => Ok((args, None)),
    }
}

/// Verification uses the endpoint the person selected, never the
/// interface name alone. A new dock can have the same name.
#[derive(Clone)]
pub(crate) struct Check {
    pub id: String,
    pub repair: Repair,
    endpoint: Option<Endpoint>,
}

impl Check {
    pub fn from(report: &Report, id: &str) -> Option<Self> {
        let repair = step(&report.action(id)?.steps)?.clone();
        let endpoint = problem(report, id).and_then(|p| p.local.clone());
        Some(Self { id: id.to_owned(), repair, endpoint })
    }

    pub fn result(&self, health: &Health) -> (&'static str, Option<String>) {
        let message = match &self.repair {
            Repair::RestoreArp(_) => en!("Doctor removed its ARP rule and kept later changes."),
            Repair::StopManager(_) => en!("Doctor stopped NetworkManager."),
            Repair::Apply(request) if request.action == Action::StartManager => {
                if health.available {
                    en!("NetworkManager is running.")
                } else {
                    en!("Doctor started NetworkManager but couldn’t verify its status.")
                }
            }
            Repair::Apply(request) => {
                let arp = request.action == Action::LimitArp;
                let recovered = self.endpoint.as_ref().and_then(|device| health.recovered(device));
                let said = match (arp, recovered) {
                    (true, Some(true)) => en!("The ARP settings are in effect. The connection has recovered."),
                    (true, Some(false)) => en!("The ARP settings are in effect. The connection hasn’t recovered yet."),
                    (true, None) => en!("The ARP settings are in effect. Doctor couldn’t verify the connection."),
                    (false, Some(true)) => en!("The connection has recovered."),
                    (false, Some(false)) => en!("The connection isn’t ready yet. Click Check Again to see if it has recovered."),
                    (false, None) => en!("Doctor couldn’t verify the connection after requesting a new lease."),
                };
                if recovered == Some(false)
                    && let Some(previous) = &self.endpoint
                    && let Some(next) = health.problems.iter().find(|p| {
                        p.current
                            && p.action == Some(Action::Renew)
                            && p.local.as_ref().is_some_and(|now| now.path == previous.path && now.ifindex == previous.ifindex && now.permanent_mac == previous.permanent_mac)
                    })
                {
                    return (said, Some(next.id.clone()));
                }
                said
            }
        };
        (message, None)
    }
}

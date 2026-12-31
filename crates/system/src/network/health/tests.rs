//! The D-Bus snapshot and NetworkManager messages describe the same
//! synthetic dock. No host connections, clocks or journals are involved.
use super::super::{Device, history::from_message};
use super::*;

const WIRED: &str = "00000000-0000-4000-8000-000000000001";
const WIFI: &str = "00000000-0000-4000-8000-000000000002";
const RADIO: &str = "02:00:00:00:02:31";
const ADDRESS: &str = "192.0.2.20";
const LEASE: &str = "dhcp4 (dock0): state changed new lease, address=192.0.2.20";
const UP: &str = "device (dock0): Activation: successful, device activated.";
const DNS: &str = "connectivity: (dock0,IPv4,8) check completed: LIMITED; resolve-error";
const LOST: &str = "platform: (dock0) signal: route   4 removed: type unicast 0.0.0.0/0 via 192.0.2.1 dev 4 metric 100 mss 0 rt-src dhcp";
const EPOCH: u64 = 1_800_000_000_000;

struct Dock {
    snapshot: Observation,
    history: History,
    now: u64,
}

impl Dock {
    fn new() -> Self {
        let mut snapshot = Observation { owner: Some(":1.20".into()), primary_device: Some("/dock0".into()), split_dns: Some(false), ..Observation::default() };
        for (name, kind, id, addr, current, permanent) in
            [("dock0", Kind::Ethernet, WIRED, ADDRESS, "02:00:00:00:01:01", "02:00:00:00:01:01"), ("wifi0", Kind::Wifi, WIFI, "192.0.3.45", RADIO, "02:00:00:00:02:01")]
        {
            let radio = kind == Kind::Wifi;
            let v4 = Family {
                method: Some("auto".into()),
                connectivity: Some(if radio { 4 } else { 3 }),
                addresses: vec![format!("{addr}/23")],
                addresses_known: true,
                default: Some(radio),
                lease_address: Some(addr.into()),
                lease_router: Some("192.0.2.1".into()),
                dhcp: Some(true),
                dns_known: true,
                dns: vec!["192.0.2.1".into()],
                gateway_known: true,
                never_default: Some(false),
                ignore_auto_routes: Some(false),
                policy_routing: Some(false),
                ..Family::default()
            };
            snapshot.devices.push(ObservedDevice {
                device: Device {
                    path: format!("/{name}"),
                    interface: name.into(),
                    kind,
                    state: 100,
                    reason: 0,
                    hw_address: permanent.into(),
                    connection: None,
                    addresses: v4.addresses.clone(),
                    gateway: None,
                    dns: v4.dns.clone(),
                    speed: None,
                },
                active: Some(format!("/active/{name}")),
                profile: Some(format!("/saved/{name}")),
                current_mac: Some(current.into()),
                permanent_mac: Some(permanent.into()),
                uuid: Some(id.into()),
                physical: Some(true),
                managed: Some(true),
                complex: false,
                v4,
                v6: Family::default(),
                flags: None,
                udi: None,
                driver: None,
                ssid: None,
                ap: None,
                strength: None,
                last_scan: None,
            });
        }
        let mut d = Self { snapshot, history: History { coverage: Coverage::Recent, events: Vec::new() }, now: 310_000 };
        d.add(1000, None, &format!("device (wifi0): Activation: starting connection 'Workshop' ({WIFI})"));
        d.add(1100, Some(WIFI), &format!("device (wifi0): set-hw-addr: set-cloned MAC address to {RADIO} (stable-ssid)"));
        d.add(1500, Some(WIFI), "device (wifi0): Activation: successful, device activated.");
        d.connect(2000);
        d
    }

    fn connect(&mut self, at: u64) {
        self.add(at, None, &format!("device (dock0): Activation: starting connection 'Dock' ({WIRED})"));
        self.add(at + 100, None, LEASE);
        self.add(at + 150, Some(WIRED), UP);
    }

    fn add(&mut self, ms: u64, id: Option<&str>, message: &str) {
        self.history.events.push(from_message(message, None, id, EPOCH + ms, ms * 1000).unwrap());
    }

    fn conflict(&mut self, at: u64, peer: &str) {
        self.add(at, Some(WIRED), &format!("device (dock0): conflict detected for IP address {ADDRESS} with host {peer}"));
    }

    fn view(&self) -> Health {
        self.view_with_protection(None)
    }

    fn view_with_protection(&self, protected: Option<Kind>) -> Health {
        let mut history = self.history.clone();
        history.events.sort_by_key(|e| e.monotonic_us);
        let endpoints = self
            .snapshot
            .devices
            .iter()
            .enumerate()
            .map(|(index, d)| {
                Some(Endpoint {
                    adapter: adapter(d.device.kind).unwrap(),
                    current_mac: d.current_mac.clone(),
                    permanent_mac: d.permanent_mac.clone(),
                    ifindex: 4 + index as u32,
                    interface: d.device.interface.clone(),
                    path: d.device.path.clone(),
                    addresses: d.v4.addresses.clone(),
                    gateway: d.v4.gateway.clone(),
                    metric: d.v4.metric,
                    arp_ignore: Some(if protected == Some(d.device.kind) { 1 } else { 0 }),
                    arp_announce: Some(if protected == Some(d.device.kind) { 2 } else { 0 }),
                })
            })
            .collect();
        diagnose(self.snapshot.clone(), Readings { endpoints, history, losses: Vec::new(), now: self.now * 1000, boot: "test-boot".into(), order: Service::ALL.to_vec() })
    }

    fn problem(&self) -> Problem {
        self.view().problem("/dock0").cloned().expect("missing current dock diagnosis")
    }
}

#[test]
fn two_reports_of_one_conflict_preserve_the_identified_peer_and_incident() {
    let mut d = Dock::new();
    d.conflict(2168, RADIO);
    let p = d.problem();
    assert_eq!((p.issue, p.action), (Issue::SelfConflict, Some(Action::LimitArp)));
    d.add(2169, None, &format!("{LEASE}, acd conflict"));
    assert_eq!(d.problem().request(), p.request());
    d.conflict(2170, RADIO);
    assert_eq!(d.problem().request(), p.request());
    d.conflict(2171, "02:00:00:00:33:01");
    let p = d.problem();
    assert_eq!((p.issue, p.action), (Issue::Conflict, None));
}

#[test]
fn a_replacement_dock_can_answer_for_an_already_protected_radio() {
    let mut d = Dock::new();
    d.snapshot.devices[0].v4.default = Some(true);
    d.snapshot.devices[0].v4.connectivity = Some(4);
    d.snapshot.devices[1].v4.default = Some(false);
    d.snapshot.devices[1].v4.connectivity = Some(3);
    let conflict = |mac: &str| format!("device (wifi0): conflict detected for IP address 192.0.3.45 with host {mac}");
    d.add(2168, Some(WIFI), &conflict("02:00:00:00:01:01"));
    let first = d.view().problem("/wifi0").unwrap().request().unwrap();
    assert_eq!(first.action, Action::LimitArp);

    d.add(30_000, Some(WIFI), "dhcp4 (wifi0): state changed new lease, address=192.0.3.45");
    let replacement = "02:00:00:00:01:02";
    d.snapshot.devices[0].permanent_mac = Some(replacement.into());
    d.snapshot.devices[0].current_mac = Some(replacement.into());
    d.connect(60_000);
    d.add(60_168, Some(WIFI), &conflict(replacement));
    let view = d.view_with_protection(Some(Kind::Wifi));
    let problem = view.problem("/wifi0").unwrap();
    let second = problem.request().unwrap();
    assert_eq!(problem.peer.as_ref().unwrap().permanent_mac.as_deref(), Some(replacement));
    assert_eq!(second.action, Action::LimitArp);
    assert_eq!(first.id, second.id);
    assert_ne!(first.incident, second.incident);

    // Undoing the first fix can leave only the second dock protected.
    d.snapshot.devices[1].v4.default = Some(true);
    d.snapshot.devices[1].v4.connectivity = Some(4);
    d.snapshot.devices[0].v4.default = Some(false);
    d.snapshot.devices[0].v4.connectivity = Some(3);
    d.conflict(90_000, RADIO);
    let view = d.view_with_protection(Some(Kind::Ethernet));
    let reversed = view.problem("/dock0").unwrap();
    assert_eq!((reversed.issue, reversed.action), (Issue::SelfConflict, Some(Action::LimitArp)));
    assert_eq!(reversed.conflict_mac.as_deref(), Some(RADIO));
}

#[test]
fn an_adapter_on_a_local_network_can_explain_a_conflict_without_authorizing_a_repair() {
    for method in ["auto", "manual"] {
        let mut d = Dock::new();
        let peer = &mut d.snapshot.devices[1].v4;
        peer.method = Some(method.into());
        peer.default = Some(false);
        peer.connectivity = Some(3);
        peer.lease_router = None;
        if method == "manual" {
            peer.dhcp = Some(false);
            peer.lease_address = None;
        }
        d.conflict(2168, RADIO);
        let p = d.problem();
        assert_eq!(p.issue, Issue::SelfConflict);
        assert!(p.request().is_none(), "the {method} peer has no router");
    }
}

#[test]
fn repeated_dhcp_timeouts_share_one_notice_until_a_lease_arrives() {
    let mut d = Dock::new();
    let f = &mut d.snapshot.devices[0].v4;
    f.addresses.clear();
    f.dhcp = Some(false);
    f.lease_address = None;
    f.lease_router = None;
    let timeout = "dhcp4 (dock0): notify: event=timeout";
    d.add(30_000, Some(WIRED), timeout);
    let first = d.problem().request().unwrap();
    assert_eq!(first.action, Action::Renew);

    d.add(90_000, Some(WIRED), timeout);
    let retry = d.problem();
    assert_eq!(retry.request().as_ref(), Some(&first));
    assert_eq!(retry.times_ms, [EPOCH + 90_000]);

    // The bounded journal can lose the first timeout. A partial
    // history temporarily removes the action. Neither is a recovery.
    d.history.events.retain(|e| e.at_ms != EPOCH + 30_000);
    d.history.coverage = Coverage::Partial;
    assert!(d.problem().request().is_none());
    d.history.coverage = Coverage::Recent;
    d.add(100_000, Some(WIRED), timeout);
    assert_eq!(d.problem().request().as_ref(), Some(&first));

    d.add(120_000, None, LEASE);
    assert!(d.view().problem("/dock0").is_none());
    d.add(150_000, Some(WIRED), timeout);
    assert_ne!(d.problem().request().unwrap().incident, first.incident);
}

#[test]
fn the_reply_requires_a_matching_wifi_activation_and_address_at_that_time() {
    for changed in ["no history", "different profile", "not up yet", "address changed", "gap"] {
        let mut d = Dock::new();
        d.conflict(2168, RADIO);
        match changed {
            "no history" => d.history.events.retain(|e| e.interface != "wifi0"),
            "different profile" => d.snapshot.devices[1].uuid = Some(WIRED.into()),
            "not up yet" => d.history.events.retain(|e| e.interface != "wifi0" || !matches!(e.kind, EventKind::Activated)),
            "address changed" => {
                d.history.events.retain(|e| !matches!(e.kind, EventKind::CurrentMac(_)));
                d.add(2199, Some(WIFI), &format!("device (wifi0): set-hw-addr: set-cloned MAC address to {RADIO} (random)"));
            }
            _ => d.history.coverage = Coverage::Partial,
        }
        let p = d.problem();
        assert_eq!((p.issue, p.confidence, p.action), (Issue::Conflict, Confidence::Uncertain, None), "{changed}");
    }
}

#[test]
fn an_unresolved_conflict_survives_fallback_but_not_reassociation() {
    let mut d = Dock::new();
    d.conflict(2168, RADIO);
    let request = d.problem().request().unwrap();
    d.now = 2 * 60 * 60 * 1000;
    d.snapshot.primary_device = Some("/wifi0".into());
    assert_eq!(d.problem().request(), Some(request));
    d.add(d.now - 80, Some(WIFI), "device (wifi0): Activation: successful, device activated.");
    assert_eq!(d.problem().action, None);
    d.connect(d.now - 250);
    assert_eq!(d.problem().issue, Issue::MissingRoute);
}

#[test]
fn renewal_for_a_duplicate_requires_the_affected_dhcp_lease() {
    let mut d = Dock::new();
    d.conflict(2168, "02:00:00:00:33:01");
    assert_eq!(d.problem().action, Some(Action::Renew));
    d.snapshot.devices[0].v4.lease_address = Some("192.0.2.99".into());
    assert_eq!(d.problem().action, None);
    d.snapshot.devices[0].v4.dhcp = Some(false);
    d.snapshot.devices[0].v4.lease_address = None;
    assert_eq!(d.problem().action, None);
}

#[test]
fn a_departed_adapter_with_an_unknown_old_address_is_not_an_external_duplicate() {
    let mut d = Dock::new();
    d.history.events.retain(|e| !matches!(e.kind, EventKind::CurrentMac(_)));
    d.conflict(2168, RADIO);
    d.add(3000, Some(WIFI), "device (wifi0): state change: activated -> disconnected (reason 'user-requested', managed-type: 'full')");
    let radio = &mut d.snapshot.devices[1];
    radio.device.state = 30;
    radio.active = None;
    radio.profile = None;
    radio.uuid = None;
    radio.current_mac = radio.permanent_mac.clone();
    for removed in [false, true] {
        if removed {
            d.snapshot.devices.pop();
        }
        let p = d.problem();
        assert_eq!((p.issue, p.action), (Issue::Conflict, None), "adapter removed: {removed}");
    }
}

#[test]
fn route_loss_after_activation_counts_but_teardown_does_not() {
    let mut d = Dock::new();
    d.snapshot.devices[0].v4.default = Some(true);
    d.snapshot.devices[0].v4.connectivity = Some(4);
    d.add(2260, None, LOST);
    d.connect(60_000);
    d.add(60_260, None, LOST);
    let view = d.view();
    let [p] = &view.problems[..] else { panic!("{view:?}") };
    assert_eq!((p.issue, p.current, p.action), (Issue::RepeatedLoss, false, None));
    assert_eq!(p.times_ms, [EPOCH + 2260, EPOCH + 60_260]);
    d.add(60_280, Some(WIRED), "device (dock0): state change: deactivating -> disconnected (reason 'user-requested', managed-type: 'full')");
    d.connect(90_000);
    assert!(d.view().problems.is_empty());
}

#[test]
fn a_replacement_dock_does_not_inherit_journal_losses() {
    let mut d = Dock::new();
    d.snapshot.devices[0].v4.default = Some(true);
    d.snapshot.devices[0].v4.connectivity = Some(4);
    d.snapshot.devices[0].v4.metric = Some(100);
    let old = LOST.replace("dev 4", "dev 3");
    d.add(2260, Some(WIRED), &old);
    d.add(30_000, None, &old);
    d.add(40_000, Some(WIRED), "device (dock0): state change: activated -> disconnected (reason 'carrier-changed', managed-type: 'full')");
    d.connect(60_000);
    assert!(d.view().problems.is_empty(), "the new dock reused the name and profile");

    d.add(60_260, None, LOST);
    assert!(d.view().problems.is_empty(), "only one loss on the current dock");
    d.add(90_000, Some(WIRED), LOST);
    let view = d.view();
    let [p] = &view.problems[..] else { panic!("{view:?}") };
    assert_eq!((p.issue, p.current, p.action), (Issue::RepeatedLoss, false, None));
    assert_eq!(p.times_ms, [EPOCH + 60_260, EPOCH + 90_000]);

    d.snapshot.devices[0].v4.never_default = Some(true);
    assert!(d.view().problems.is_empty());
    d.snapshot.devices[0].v4.never_default = Some(false);
    d.snapshot.devices[0].v4.policy_routing = Some(true);
    assert!(d.view().problems.is_empty());
    d.snapshot.devices[0].v4.policy_routing = Some(false);
    d.snapshot.devices[0].v4.method = Some("disabled".into());
    d.snapshot.devices[0].v6.default = Some(true);
    d.snapshot.devices[0].v6.connectivity = Some(4);
    assert!(d.view().problems.is_empty());
}

#[test]
fn withdrawals_of_other_priorities_do_not_make_a_route_loss_recur() {
    let mut d = Dock::new();
    let zero = LOST.replace("metric 100", "metric 0");
    d.add(30_000, None, LOST);
    d.add(60_000, None, &zero);
    d.snapshot.devices[0].v4.route_metric = Some(-1);
    let p = d.problem();
    assert_eq!((p.issue, p.action), (Issue::MissingRoute, Some(Action::Renew)));
    assert_eq!(p.times_ms, [EPOCH + 60_000]);

    d.add(90_000, None, LOST);
    d.add(120_000, None, &zero.replace("192.0.2.1", "192.0.2.254"));
    d.snapshot.devices[0].v4.route_metric = Some(0);
    assert_eq!(d.problem().times_ms, [EPOCH + 60_000]);
    let f = &mut d.snapshot.devices[0].v4;
    f.route_metric = Some(-1);
    f.default = Some(true);
    f.connectivity = Some(4);
    f.metric = Some(0);
    assert!(d.view().problems.is_empty());

    d.snapshot.devices[0].v4.metric = Some(100);
    let view = d.view();
    let [p] = &view.problems[..] else { panic!("{view:?}") };
    assert_eq!(p.times_ms, [EPOCH + 30_000, EPOCH + 90_000]);
    d.snapshot.devices[0].v4.gateway_known = false;
    assert!(d.view().problems.is_empty());
    d.snapshot.devices[0].v4.gateway_known = true;
    d.snapshot.devices[0].v4.multiple_lease_routers = true;
    assert!(d.view().problems.is_empty());
}

#[test]
fn changing_service_order_keeps_genuine_losses_and_ignores_metric_replacements() {
    let mut d = Dock::new();
    d.snapshot.devices[0].v4.default = Some(true);
    d.snapshot.devices[0].v4.connectivity = Some(4);
    d.snapshot.devices[0].v4.metric = Some(100);
    let added = LOST.replace("removed", "  added");
    let lower = added.replace("metric 100", "metric 200");
    let removed = LOST.replace("metric 100", "metric 200");
    // Reapply the order twice. Either route can change first.
    let changes: [(u64, &str); 8] = [(30_000, LOST), (30_010, &lower), (40_000, &removed), (40_010, &added), (60_000, &lower), (60_010, LOST), (70_000, &removed), (70_010, &added)];
    for (at, message) in changes {
        d.history.events.extend(from_message(message, None, None, EPOCH + at, at * 1000));
    }
    assert!(d.view().problems.is_empty());

    // A quick recovery at the same metric, an unrelated addition and
    // a much later fallback still leave three distinct losses.
    d.add(90_000, None, LOST);
    d.add(90_010, None, &added);
    d.add(120_000, None, LOST);
    d.add(120_010, None, &lower.replace("dev 4", "dev 9"));
    d.add(150_000, None, LOST);
    d.add(170_000, None, &lower);
    let view = d.view();
    let [p] = &view.problems[..] else { panic!("{view:?}") };
    assert_eq!(p.times_ms, [EPOCH + 90_000, EPOCH + 120_000, EPOCH + 150_000]);
}

#[test]
fn a_current_lookup_failure_takes_priority_over_earlier_route_losses() {
    let mut d = Dock::new();
    d.snapshot.devices[0].v4.default = Some(true);
    d.add(30_000, None, LOST);
    d.add(60_000, None, LOST);
    d.add(290_000, None, DNS);
    assert_eq!(d.problem().issue, Issue::Dns);
    d.snapshot.devices[0].v4.default = None;
    assert!(d.view().problems.is_empty(), "an unknown default is not a recovered route");
}

#[test]
fn an_unscoped_dns_failure_before_the_current_connection_stays_historical() {
    let mut d = Dock::new();
    d.snapshot.devices[0].v4.default = Some(true);
    d.add(270_000, None, DNS);
    d.add(280_000, Some(WIRED), UP);
    assert_eq!(d.problem().issue, Issue::Limited);
    d.add(290_000, None, DNS);
    assert_eq!(d.problem().issue, Issue::Dns);
}

#[test]
fn an_intervening_success_keeps_a_new_loss_separate_from_an_old_conflict() {
    let mut d = Dock::new();
    d.conflict(2168, RADIO);
    d.add(10_000, None, "connectivity: (wifi0,IPv4,9) check completed: FULL; expected response");
    assert_eq!(d.problem().action, Some(Action::LimitArp));
    d.add(20_000, None, "connectivity: (dock0,IPv4,10) check completed: FULL; expected response");
    d.add(30_000, None, LOST);
    let p = d.problem();
    assert_eq!((p.issue, p.action), (Issue::MissingRoute, Some(Action::Renew)));
    d.conflict(31_000, RADIO);
    let p = d.problem();
    assert_eq!((p.issue, p.times_ms), (Issue::SelfConflict, vec![EPOCH + 31_000]));

    let f = &mut d.snapshot.devices[0].v4;
    f.addresses.clear();
    f.dhcp = Some(false);
    f.lease_address = None;
    f.lease_router = None;
    d.add(40_000, Some(WIRED), "device (dock0): ip:dhcp4: DHCP failing: timeout getting lease");
    assert_eq!(d.problem().issue, Issue::NoAddress);
    d.add(50_000, None, "connectivity: (dock0,IPv4,11) check completed: FULL; expected response");
    assert!(d.view().problem("/dock0").is_none());
}

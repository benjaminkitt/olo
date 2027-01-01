//! Network Preferences, Deskbar and Doctor reading the same private
//! NetworkManager. Every test owns its bus, network files and event history.

#[path = "nm_diagnostics/manager.rs"]
mod manager;
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_system::network::{
    self, Kind,
    health::{self, Action, Confidence, Issue},
    observed::{self, Observation, ObservedDevice},
};
use serde_json::Value;

const GUARD: Duration = Duration::from_secs(60);
const MOCK: &str = env!("CARGO_BIN_EXE_nm-fake");

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn private(command: &mut Command, dir: &Path, address: &str) {
    command
        .env_clear()
        .env("HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env("TMPDIR", dir)
        .env("DBUS_SYSTEM_BUS_ADDRESS", address)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("OLO_NM_BUS", address)
        .env("OLO_NET_ROOT", dir.join("root"))
        .stdin(Stdio::null());
}

/// Keep process-wide environment and the reader's cached connection in
/// a single test child. Its parent owns and reaps the fake on any failure.
fn isolated(flags: &[&str], check: impl FnOnce()) {
    let thread = std::thread::current();
    let test = thread.name().expect("test name");
    let child = test_invocation::Invocation { marker: "OLO_TEST_NM_DIAGNOSTICS", test, args: &["--exact", test, "--nocapture"] };
    if child.is_child() {
        assert!(std::env::var("OLO_NM_BUS").unwrap().starts_with("unix:path=/"));
        assert!(Path::new(&std::env::var_os("OLO_NET_ROOT").unwrap()).is_absolute());
        check();
        std::fs::write(Path::new(&std::env::var_os("HOME").unwrap()).join("checked"), b"ok").unwrap();
        return;
    }
    let folder = test_dir::with_limit("nm-links-", 100);
    let dir = folder.path();
    std::fs::create_dir(dir.join("root")).unwrap();
    let bus = format!("unix:path={}/bus", dir.display());
    std::thread::scope(|scope| {
        let (stop, stopped) = async_channel::bounded::<()>(1);
        let (listening, ready) = mpsc::channel();
        let address = &bus;
        scope.spawn(move || {
            async_io::block_on(async {
                let mut server = olo_bus::bus::Bus::for_address(Some(address)).await.unwrap();
                listening.send(()).unwrap();
                futures_lite::future::or(server.run(), async {
                    let _ = stopped.recv().await;
                    Ok(())
                })
                .await
                .unwrap();
                server.cleanup().await.unwrap();
            });
        });
        ready.recv_timeout(GUARD).expect("private bus never started");
        let serve = |flags: &[&str]| {
            let mut command = Command::new(MOCK);
            private(&mut command, dir, &bus);
            Process(command.args(["--address", &bus]).args(flags).spawn().expect("start nm-fake"))
        };
        let mut service = if flags.is_empty() {
            None
        } else {
            let mut fake = serve(flags);
            let conn = zbus::blocking::connection::Builder::address(bus.as_str()).unwrap().method_timeout(GUARD).build().unwrap();
            let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
            let end = Instant::now() + GUARD;
            while !dbus.name_has_owner("org.freedesktop.NetworkManager".try_into().unwrap()).unwrap() {
                assert!(fake.0.try_wait().unwrap().is_none(), "nm-fake exited before taking its bus name");
                assert!(Instant::now() < end, "nm-fake never took its bus name");
                std::thread::sleep(Duration::from_millis(30));
            }
            Some(fake)
        };
        let mut command = Command::new(std::env::current_exe().unwrap());
        private(&mut command, dir, &bus);
        let mut probe = Process(child.prepare(&mut command).spawn().expect("start diagnostics test"));
        let end = Instant::now() + GUARD;
        // Only the lifecycle test requests these changes. Keep the fake
        // in the parent so even a hung test leaves no service behind.
        let mut phases = ["start", "stop", "restart"].into_iter().peekable();
        loop {
            if let Some(&phase) = phases.peek()
                && dir.join(phase).exists()
            {
                phases.next();
                if phase == "stop" {
                    drop(service.take());
                } else {
                    assert!(service.is_none());
                    service = Some(serve(&["--dock"]));
                }
            }
            if let Some(status) = probe.0.try_wait().unwrap() {
                assert!(status.success(), "{test} exited {status}");
                break;
            }
            assert!(Instant::now() < end, "{test} did not finish on the private bus");
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(std::fs::read(dir.join("checked")).unwrap(), b"ok", "the child must run its assertions");
        drop(stop);
    });
}

fn tell(case: &str) -> Value {
    let bus = std::env::var("OLO_NM_BUS").unwrap();
    let reply = Command::new(MOCK).args(["--address", &bus, "--tell", case]).output().expect("nm-fake --tell");
    assert!(reply.status.success(), "nm-fake --tell {case}: {}", String::from_utf8_lossy(&reply.stderr));
    serde_json::from_slice(&reply.stdout).unwrap()
}

fn device<'a>(observation: &'a Observation, interface: &str) -> &'a ObservedDevice {
    observation.devices.iter().find(|d| d.device.interface == interface).unwrap_or_else(|| panic!("missing {interface}"))
}

fn state<'a>(reply: &'a Value, interface: &str) -> &'a Value {
    reply["devices"].as_array().unwrap().iter().find(|d| d["interface"] == interface).unwrap_or_else(|| panic!("missing {interface}"))
}

fn current(case: &str) -> Observation {
    tell(case);
    observed::current().expect("read the fake's current links")
}

#[test]
fn an_absent_network_manager_does_not_fall_back_to_the_system_bus() {
    isolated(&[], || {
        assert!(observed::current().is_err());
        let view = health::scan();
        assert!(!view.available);
        assert!(view.problems.iter().all(|p| p.request().is_none()));
    });
}

#[test]
fn an_unsupported_network_manager_is_not_a_healthy_empty_list() {
    isolated(&["--unsupported"], || {
        assert!(observed::current().is_err());
        assert!(network::status().is_err());
        assert!(!health::scan().available);
    });
}

#[test]
fn the_selected_route_wins_over_enumeration_order_and_pending_preferences() {
    isolated(&["--dock", "--extra-wired", "enp4s0"], || {
        let first = observed::current().unwrap();
        let wired = device(&first, "enp3s0");
        assert_eq!(wired.v4.metric, Some(100));
        assert_eq!(wired.v4.addresses, ["10.64.8.20/23"]);
        assert_eq!(wired.v4.lease_address.as_deref(), Some("10.64.8.20"));
        assert_eq!(wired.v4.lease_router.as_deref(), Some("10.64.8.1"));
        assert!(wired.v4.expiry.is_some_and(|n| n > 0));
        let wifi = device(&first, "wlan0");
        assert_eq!(wifi.v4.metric, Some(600));
        assert_eq!(wifi.ssid.as_deref(), Some("Workshop"));
        assert_eq!(wifi.current_mac.as_deref(), Some("02:00:00:00:02:01"));
        assert_eq!(wifi.permanent_mac.as_deref(), Some("02:00:00:00:02:02"));
        let another = current("dock prefer-extra");
        let second = device(&another, "enp4s0");
        assert_eq!(another.primary_device.as_ref(), Some(&second.device.path));
        assert_eq!(network::links().unwrap().wired.unwrap().interface, "enp4s0");
        let changed = current("dock prefer-wifi");
        assert_eq!(changed.primary_device.as_ref(), Some(&wifi.device.path));
        assert_eq!(network::links().unwrap().primary, Some(Kind::Wifi));
        let rotated = current("dock randomize");
        assert_ne!(device(&rotated, "wlan0").current_mac, wifi.current_mac);
        assert_eq!(device(&rotated, "wlan0").permanent_mac, wifi.permanent_mac);
        let panel = network::status().unwrap();
        assert!(panel.owner.is_some());
        assert_eq!(panel.owner, rotated.owner);
        assert_eq!(panel.health.primary.as_ref(), Some(&wifi.device.path));
        assert_eq!(panel.health.device(&wifi.device.path).unwrap().current_mac, device(&rotated, "wlan0").current_mac);
        assert_eq!(tell("state")["checks"], 0, "reading details must not ask for a network probe");
    });
}

#[test]
fn the_shared_wifi_row_disconnects_the_adapter_in_use() {
    isolated(&["--wired", "--wifi", "Workshop", "--wifi", "Workshop"], || {
        let links = observed::current().unwrap();
        let first = device(&links, "wlan0");
        let second = device(&links, "wlan1");
        let selected = || {
            let mut rows = network::status().unwrap().networks;
            assert_eq!(rows.len(), 1);
            let row = rows.pop().unwrap();
            assert!(row.active && row.ssid == "Workshop");
            row.device
        };

        // While Ethernet is primary, the panel shows the first connected radio.
        assert_eq!(selected(), first.device.path);
        tell("wired down");
        assert_eq!(selected(), first.device.path);

        // Move the route to the second radio without dropping either link.
        network::update_profile(second.profile.as_deref().unwrap(), |settings| {
            settings.get_mut("ipv4").unwrap().insert("route-metric".into(), 10i64.into());
            Ok(())
        })
        .unwrap();
        network::reapply(&second.device.path).unwrap();
        assert_eq!(tell("state")["primary"], "wlan1");
        network::disconnect(&selected()).unwrap();
        let after = tell("state");
        assert_eq!(state(&after, "wlan0")["deactivations"], 0);
        assert_eq!(state(&after, "wlan1")["deactivations"], 1);
        assert_eq!(selected(), first.device.path);
    });
}

#[test]
fn missing_route_data_and_missing_settings_do_not_invent_a_network_problem() {
    isolated(&["--dock"], || {
        let observed = current("dock no-route-data");
        let v4 = &device(&observed, "enp3s0").v4;
        assert_eq!((v4.default, v4.metric, v4.gateway.as_deref()), (None, None, Some("10.64.8.1")));
        assert!(!health::scan().problems.iter().any(|p| p.issue == Issue::MissingRoute));
        let observed = current("dock no-applied");
        let wired = device(&observed, "enp3s0");
        assert!(wired.complex);
        assert_eq!((wired.v4.method.as_deref(), wired.v4.never_default, wired.v4.ignore_auto_routes), (None, None, None));
        assert_eq!((wired.v4.default, wired.v4.dhcp), (Some(true), Some(true)));
        let observed = current("dock no-permanent");
        let wifi = device(&observed, "wlan0");
        assert_eq!(wifi.permanent_mac, None);
        assert_eq!(wifi.current_mac.as_deref(), Some("02:00:00:00:02:01"));
        let observed = current("dock mismatch");
        assert!(observed.primary.is_some() && observed.primary_device.is_none() && observed.links.primary.is_none() && observed.complex);
    });
}

#[test]
fn ipv6_local_only_and_tunnel_routes_are_not_missing_dhcp_gateways() {
    isolated(&["--dock"], || {
        let observed = current("dock ipv6-only");
        let wired = device(&observed, "enp3s0");
        assert_eq!(wired.v4.method.as_deref(), Some("disabled"));
        assert_eq!(wired.v6.addresses, ["2001:db8:8::20/64"]);
        assert_eq!(wired.v6.gateway.as_deref(), Some("fe80::1"));
        assert_eq!(wired.v6.dns, ["2001:db8:8::53"]);
        assert_eq!((wired.v6.default, wired.v6.metric), (Some(true), Some(100)));
        let links = network::links().unwrap();
        let wifi = links.wifi_device.as_ref().unwrap();
        assert_eq!(links.health.device(&wifi.path).unwrap().v4.default, Some(true));
        assert!(!links.health.fallback(&wifi.path), "Wi-Fi carries IPv4 while Ethernet carries IPv6");
        for what in ["dock ipv6-only", "dock local-only", "dock split-dns", "dock vpn", "dock bridge", "dock bond", "dock vlan", "dock vm", "dock virtual-nic", "dock policy"] {
            let shown = current(what);
            if what == "dock split-dns" {
                assert_eq!(shown.split_dns, Some(true));
            }
            if what == "dock local-only" {
                assert_eq!(device(&shown, "enp3s0").v4.never_default, Some(true));
            }
            if what == "dock virtual-nic" {
                assert_eq!(device(&shown, "enp3s0").physical, Some(false));
            }
            if matches!(what, "dock vpn" | "dock bridge" | "dock bond" | "dock vlan" | "dock vm" | "dock policy") {
                assert!(shown.complex || shown.devices.iter().any(|d| d.complex), "{what}");
            }
            let health = health::scan();
            assert!(!health.problems.iter().any(|p| p.action.is_some() || p.issue == Issue::MissingRoute), "{what}: {:?}", health.problems);
        }
        tell("dock healthy");
        tell("portal https://sign-in.example.test/");
        assert_eq!(network::links().unwrap().portal.unwrap().url, "https://sign-in.example.test/");
        assert!(health::scan().problems.iter().all(|p| p.action.is_none()));
        assert_eq!(tell("state")["checks"], 0);
    });
}

fn seen(rx: &mpsc::Receiver<network::Links>, label: &str, matches: impl Fn(&network::Links) -> bool) -> network::Links {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let links = rx.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap_or_else(|_| panic!("no signal for {label}"));
        if matches(&links) {
            return links;
        }
    }
}

#[test]
fn a_dock_conflict_survives_the_primary_handoff_and_stops_matching_after_replacement() {
    isolated(&["--dock"], || {
        let (tx, rx) = mpsc::channel();
        network::watch_links(move |links| {
            let _ = tx.send(links);
        })
        .unwrap();
        let good = seen(&rx, "healthy overlap", |l| l.primary == Some(Kind::Ethernet));
        assert!(good.health.problems.is_empty());
        assert!(good.health.fallback(&good.wifi_device.as_ref().unwrap().path));

        tell("dock conflict");
        let during = seen(&rx, "address retained without a default route", |l| l.health.problems.iter().any(|p| p.issue == Issue::SelfConflict));
        let issue = during.health.problems.iter().find(|p| p.issue == Issue::SelfConflict).unwrap();
        assert_eq!(issue.confidence, Confidence::Confirmed);
        assert_eq!(issue.action, Some(Action::LimitArp));
        assert_eq!(issue.conflict_mac.as_deref(), Some("02:00:00:00:02:01"));
        assert_eq!(issue.peer.as_ref().unwrap().interface, "wlan0");
        let ethernet = issue.local.as_ref().unwrap();
        assert_eq!(ethernet.interface, "enp3s0");
        assert!(ethernet.gateway.is_none());
        let dock = during.health.device(&ethernet.path).unwrap();
        assert_eq!((dock.v6.default, dock.v6.connectivity), (Some(false), None));
        let v4 = &dock.v4;
        assert_eq!((v4.default, v4.dhcp, v4.lease_router.as_deref()), (Some(false), Some(true), Some("10.64.8.1")));
        assert_eq!(during.health.using_instead(issue), None);
        let repair = issue.request().unwrap();

        tell("dock failover");
        let after = seen(&rx, "the same incident with Wi-Fi primary", |l| l.primary == Some(Kind::Wifi));
        let live = after.health.problem(&ethernet.path).unwrap();
        assert_eq!(live.incident, issue.incident);
        assert_eq!(after.health.using_instead(live), Some(olo_system::netconf::Service::Wifi));
        assert_eq!(network::status().unwrap().health.problem(&ethernet.path).unwrap().incident, issue.incident);
        assert_eq!(health::recheck(&repair).unwrap().incident, issue.incident);
        let untouched = tell("state");
        assert_eq!(state(&untouched, "enp3s0")["activations"], 0);
        assert_eq!(state(&untouched, "wlan0")["activations"], 0);
        assert_eq!(untouched["checks"], 0);

        tell("dock unplug");
        seen(&rx, "the removed dock", |l| l.wired.is_none());
        tell("dock replace");
        let new = seen(&rx, "another dock using the same interface name", |l| l.primary == Some(Kind::Ethernet));
        assert!(new.health.problems.is_empty());
        assert_ne!(new.health.device(&ethernet.path).unwrap().permanent_mac, ethernet.permanent_mac);
        assert!(health::recheck(&repair).is_err());
    });
}

#[test]
fn an_old_conflict_or_a_permanent_only_match_cannot_authorize_local_changes() {
    isolated(&["--dock"], || {
        for what in ["dock stale", "dock wrong-profile", "dock permanent", "dock missing-history"] {
            tell(what);
            let diagnosis = health::scan();
            assert!(diagnosis.problems.iter().all(|p| p.issue != Issue::SelfConflict && p.action != Some(Action::LimitArp)), "{what}: {:?}", diagnosis.problems);
        }
        tell("dock conflict");
        let prior = health::scan();
        let request = prior.problems.iter().find(|p| p.issue == Issue::SelfConflict).and_then(|p| p.request()).unwrap();
        tell("dock randomize");
        assert!(health::recheck(&request).is_err());
        tell("dock static");
        assert!(health::scan().problems.iter().all(|p| p.action.is_none()), "never change a static duplicate");
        tell("dock external");
        let other = health::scan();
        assert!(other.problems.iter().any(|p| p.issue == Issue::Duplicate && p.action != Some(Action::LimitArp)), "{other:?}");
    });
}

#[test]
fn route_repair_rechecks_physical_ethernet_and_the_active_network() {
    use network::repair::{Outcome, attempt, candidates, for_panel};

    isolated(&["--dock"], || {
        tell("wired missing");
        let pending = candidates().unwrap().pop().expect("ordinary Ethernet lost its routes");
        for case in ["dock virtual-nic", "dock vpn", "dock vlan", "dock policy"] {
            tell(case);
            let view = health::scan();
            let link = view.device(&pending.device).unwrap();
            assert!(pending.matches(link), "{case} changed the lease or activation");
            assert_eq!(link.v4.default, Some(false));
            assert!(view.complex || link.complex);
            assert!(candidates().unwrap().is_empty(), "{case} was offered to the automatic worker");
            assert!(for_panel(&view).unwrap().is_empty(), "{case} was offered to the panel");
            for automatic in [false, true] {
                assert_eq!(attempt(&pending, automatic).unwrap(), Outcome::Obsolete, "{case}");
            }
            assert_eq!(state(&tell("state"), "enp3s0")["attempts"], 0);
        }
        // This external TUN has no routes and its address is outside
        // the dock subnet. A tunnel inside that subnet is not independent.
        tell("dock vm");
        let mut view = health::scan();
        assert!(view.complex);
        assert_eq!(candidates().unwrap(), [pending.clone()]);
        assert_eq!(for_panel(&view).unwrap(), [pending.clone()]);
        let tunnel = view.devices.iter_mut().find(|d| d.device.interface == "vnet0").unwrap();
        tunnel.v4.addresses = vec!["10.64.9.77/32".into()];
        assert!(for_panel(&view).unwrap().is_empty());

        tell("dock healthy");
        let mut view = health::scan();
        assert_eq!(for_panel(&view).unwrap(), [pending.clone()]);
        // A partial ActiveConnections read can leave every visible device looking ordinary.
        view.complex = true;
        assert!(for_panel(&view).unwrap().is_empty());
        view.complex = false;
        let link = view.devices.iter_mut().find(|d| d.device.path == pending.device).unwrap();
        link.physical = None;
        assert!(for_panel(&view).unwrap().is_empty(), "the panel could not establish the adapter type");

        // The wired lease stays the same while Wi-Fi starts using policy routing.
        let wifi = view.devices.iter().find(|d| d.device.interface == "wlan0").unwrap();
        network::update_profile(wifi.profile.as_deref().unwrap(), |settings| {
            settings.get_mut("ipv4").unwrap().insert("route-table".into(), 120u32.into());
            Ok(())
        })
        .unwrap();
        network::reapply(&wifi.device.path).unwrap();
        let now = health::scan();
        assert_eq!(now.device(&wifi.device.path).unwrap().v4.policy_routing, Some(true));
        assert!(pending.matches(now.device(&pending.device).unwrap()));
        assert!(candidates().unwrap().is_empty());
        assert!(for_panel(&now).unwrap().is_empty());
        assert_eq!(attempt(&pending, true).unwrap(), Outcome::Obsolete);
        assert_eq!(state(&tell("state"), "enp3s0")["attempts"], 0);
    });
}

#[test]
fn route_repair_waits_for_a_dock_address_conflict_to_clear() {
    use network::repair::{Outcome, attempt, candidates};
    isolated(&["--dock"], || {
        let events = Path::new(&std::env::var_os("OLO_NET_ROOT").unwrap()).join("run/olo-nm-test/events.jsonl");
        for (case, issue) in [("dock conflict", Issue::SelfConflict), ("dock external", Issue::Duplicate)] {
            tell(case);
            let history = std::fs::read(&events).unwrap();
            // The journal can report a conflict after the first route check.
            // Keep the exact activation, applied version and lease unchanged.
            std::fs::write(&events, []).unwrap();
            let found = candidates().unwrap();
            assert_eq!(found.len(), 1, "{case}");
            let pending = &found[0];
            std::fs::write(&events, history).unwrap();
            let now = health::scan();
            assert!(pending.matches(now.device(&pending.device).unwrap()));
            assert_eq!(now.problem(&pending.device).unwrap().issue, issue);
            assert!(candidates().unwrap().is_empty());
            for automatic in [true, false] {
                assert_eq!(attempt(pending, automatic).unwrap(), Outcome::Obsolete);
            }
            let counts = tell("state");
            let dock = state(&counts, "enp3s0");
            assert_eq!(dock["attempts"], 0);
            assert_eq!(dock["activations"], 0);
            assert_eq!(dock["deactivations"], 0);
        }
        let missing = ethernet_problem("dock missing-route");
        let request = missing.request().unwrap();
        let before = tell("state");
        let found = candidates().unwrap();
        assert_eq!(found.len(), 1);
        // Let the automatic worker win while Doctor is confirming the
        // request, after its first scan and before it contacts the device.
        let entered = std::cell::Cell::new(false);
        let repaired = std::cell::Cell::new(false);
        let renewal = health::renew_while(&request, &|| {
            if entered.replace(true) && !repaired.replace(true) {
                assert_eq!(attempt(&found[0], true).unwrap(), Outcome::Submitted);
            }
            false
        });
        assert!(repaired.get());
        assert!(renewal.is_err());
        assert!(candidates().unwrap().is_empty());
        // An open Doctor confirmation must not restart the recovered link.
        assert!(health::renew(&request).is_err());
        let after = tell("state");
        let dock = state(&after, "enp3s0");
        assert_eq!(dock["active"], state(&before, "enp3s0")["active"]);
        assert_eq!(dock["last_reapply"]["unchanged"], true);
        assert_eq!(dock["last_reapply"]["flags"], 1);
        assert_eq!(dock["attempts"], 1);
        assert_eq!(dock["activations"], 0);
        assert_eq!(dock["deactivations"], 0);
        assert_eq!(health::scan().recovered(missing.local.as_ref().unwrap()), Some(true));
    });
}

#[test]
fn a_lost_renewal_reply_does_not_mean_the_request_was_refused() {
    isolated(&["--dock"], || {
        let fault = ethernet_problem("dock missing-route");
        let request = fault.request().unwrap();
        tell("dock refuse");
        let refused = health::renew(&request).unwrap_err();
        tell("dock lost-reply");
        let unknown = health::renew(&request).unwrap_err();
        let after = tell("state");
        assert_eq!(state(&after, "enp3s0")["activations"], 2, "each explicit request runs once");
        assert_eq!(state(&after, "enp3s0")["deactivations"], 0);
        assert_eq!(health::scan().recovered(fault.local.as_ref().unwrap()), Some(true));
        assert_eq!(after["checks"], 0);
        assert_ne!(unknown, refused, "a missing reply leaves the outcome unknown");
    });
}

#[test]
fn renewal_uses_the_same_profile_and_device_only_after_confirmation() {
    isolated(&["--dock"], || {
        let read = |what: &str, issue: Issue| {
            tell(what);
            let health = health::scan();
            health.problems.iter().find(|p| p.issue == issue).and_then(|p| p.request()).unwrap_or_else(|| panic!("{what}: {:?}", health.problems))
        };
        let old = read("dock no-dhcp", Issue::NoAddress);
        assert_eq!(old.action, Action::Renew);
        let now = read("dock missing-route", Issue::MissingRoute);
        assert_eq!(now.action, Action::Renew);
        assert!(health::renew(&old).is_err(), "stale confirmation");
        let before = tell("dock refuse");
        assert_eq!(state(&before, "enp3s0")["activations"], 0, "opening and cancelling the request");
        assert!(health::renew(&now).is_err());
        let refused = tell("dock accept");
        let dock = state(&refused, "enp3s0");
        assert_eq!(dock["activations"], 1);
        assert_eq!(dock["deactivations"], 0);
        assert_eq!(dock["active"], state(&before, "enp3s0")["active"]);
        assert_eq!(dock["gateway"], "");
        assert_eq!(dock["requested_profile"], "/org/freedesktop/NetworkManager/Settings/1");
        assert_eq!(dock["requested_device"], "/org/freedesktop/NetworkManager/Devices/1");
        health::renew(&now).unwrap();
        let recovered = tell("state");
        let restored = state(&recovered, "enp3s0");
        assert_ne!(restored["active"], dock["active"]);
        assert_eq!(restored["gateway"], "10.64.8.1");
        assert_eq!(restored["activations"], 2);
        assert_eq!(restored["deactivations"], 0);
        assert_eq!(restored["requested_profile"], dock["requested_profile"]);
        assert_eq!(restored["requested_device"], dock["requested_device"]);
        assert_eq!(state(&before, "wlan0"), state(&recovered, "wlan0"));
        assert!(health::scan().problems.is_empty());
        assert!(health::renew(&now).is_err(), "the connection has already recovered");
        assert_eq!(state(&tell("state"), "enp3s0")["activations"], 2);
    });
}

#[test]
fn a_dhcp_timeout_is_visible_even_without_a_connectivity_result() {
    isolated(&["--dock"], || {
        tell("dock unchecked-dhcp");
        tell("wifi down");
        let view = health::scan();
        let wired = view.devices.iter().find(|d| d.device.interface == "enp3s0").unwrap();
        assert_eq!(wired.v4.connectivity, None);
        let p = view.problem(&wired.device.path).expect("DHCP failure on the only active link");
        assert_eq!((p.issue, p.action), (Issue::NoAddress, Some(Action::Renew)));
        assert_eq!(tell("state")["checks"], 0);
    });
}

#[test]
fn a_reported_resolution_failure_is_not_inferred_from_an_empty_resolver_list() {
    isolated(&["--dock"], || {
        tell("dock no-dns");
        assert!(health::scan().problems.iter().all(|p| p.issue != Issue::Dns));
        tell("dock dns-failure");
        assert!(health::scan().problems.iter().any(|p| p.issue == Issue::Dns && p.action.is_none()));
        tell("dock dns-recovered");
        let view = health::scan();
        assert!(view.problems.iter().all(|p| p.issue != Issue::Dns), "the lookup has succeeded since");
        assert!(view.problems.iter().any(|p| p.issue == Issue::Limited));
        let split = current("dock split-dns-failure");
        assert_eq!(split.split_dns, Some(true));
        assert!(health::scan().problems.iter().all(|p| p.issue != Issue::Dns));
        let six = current("dock dns6-failure");
        let dock = device(&six, "enp3s0");
        assert_eq!((dock.v4.connectivity, dock.v6.connectivity), (Some(4), Some(3)));
        assert!(health::scan().problems.iter().all(|p| p.issue != Issue::Dns));
        assert_eq!(tell("state")["checks"], 0);
    });
}

#[test]
fn distinct_route_losses_on_the_same_profile_are_historical_after_recovery() {
    isolated(&["--dock"], || {
        for what in ["dock repeated", "dock repeated-unscoped"] {
            tell(what);
            let view = health::scan();
            let old = view.problems.iter().find(|p| p.issue == Issue::RepeatedLoss).unwrap_or_else(|| panic!("{what}: {view:?}"));
            assert!(!old.current && old.action.is_none());
            assert_eq!(old.times_ms.len(), 3);
        }
    });
}

#[test]
fn ipv6_alone_does_not_confirm_a_dhcpv4_renewal() {
    isolated(&["--dock"], || {
        let failed = ethernet_problem("dock no-dhcp");
        assert_eq!(failed.issue, Issue::NoAddress);
        let local = failed.local.as_ref().unwrap();
        assert!(local.addresses.is_empty());
        tell("dock stuck");
        health::renew(&failed.request().unwrap()).unwrap();

        tell("dock ipv6-only");
        let six = health::scan();
        let wired = six.device(&local.path).unwrap();
        assert_eq!(wired.v4.default, Some(false));
        assert_eq!((wired.v6.default, wired.v6.connectivity), (Some(true), Some(4)));
        assert_eq!(six.recovered(local), Some(false));

        tell("dock healthy");
        assert_eq!(health::scan().recovered(local), Some(true));
        assert_eq!(tell("state")["checks"], 0);
    });
}

struct Renewal {
    dock: health::Endpoint,
    result: mpsc::Receiver<Result<(), String>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

fn pending_renewal() -> Renewal {
    let fault = ethernet_problem("dock no-dhcp");
    let request = fault.request().unwrap();
    let before = tell("dock hold");
    let (tx, result) = mpsc::channel();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::spawn(move || {
        let _ = tx.send(health::renew_while(&request, &|| stopped.load(std::sync::atomic::Ordering::Relaxed)));
    });
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let current = tell("state");
        let dock = state(&current, "enp3s0");
        if dock["state"] == 70 {
            assert_ne!(dock["active"], "/");
            assert_ne!(dock["active"], state(&before, "enp3s0")["active"]);
            assert_eq!(dock["activations"], 1);
            assert_eq!(dock["gateway"], "");
            break;
        }
        assert!(Instant::now() < end, "no pending activation");
        std::thread::sleep(Duration::from_millis(15));
    }
    tell("strength 23");
    assert!(matches!(result.recv_timeout(Duration::from_millis(300)), Err(mpsc::RecvTimeoutError::Timeout)), "an accepted request returned while the dock was still acquiring its lease");
    Renewal { dock: fault.local.unwrap(), result, stop }
}

#[test]
fn stopping_a_renewal_never_disconnects_or_repeats_the_request() {
    isolated(&["--dock"], || {
        let fault = ethernet_problem("dock no-dhcp");
        assert!(health::renew_while(&fault.request().unwrap(), &|| true).is_err());
        assert_eq!(state(&tell("state"), "enp3s0")["activations"], 0);
        let Renewal { dock, result, stop } = pending_renewal();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(result.recv_timeout(Duration::from_secs(2)).expect("the stop should end the wait").is_err());
        let held = tell("state");
        assert_eq!(state(&held, "enp3s0")["state"], 70);
        let after = tell("dock finish");
        assert_eq!(state(&after, "enp3s0")["active"], state(&held, "enp3s0")["active"]);
        assert_eq!(state(&after, "enp3s0")["activations"], 1);
        assert_eq!(state(&after, "enp3s0")["deactivations"], 0);
        assert_eq!(health::scan().recovered(&dock), Some(true));
        assert_eq!(after["checks"], 0);
    });
}

#[test]
fn renewal_waits_for_the_requested_activation_before_doctor_checks_the_route() {
    isolated(&["--dock"], || {
        let Renewal { dock, result, .. } = pending_renewal();
        let restored = tell("dock finish");
        result.recv_timeout(Duration::from_secs(3)).expect("activation finished").unwrap();
        assert_eq!(state(&restored, "enp3s0")["gateway"], "10.64.8.1");
        assert_eq!(health::scan().recovered(&dock), Some(true));
        let after = tell("state");
        assert_eq!(state(&after, "enp3s0")["activations"], 1);
        assert_eq!(state(&after, "enp3s0")["deactivations"], 0);
        assert_eq!(after["checks"], 0);
    });
}

#[test]
fn renewal_cannot_finish_on_a_replacement_dock() {
    isolated(&["--dock"], || {
        let Renewal { dock, result, .. } = pending_renewal();
        tell("dock replace");
        assert!(result.recv_timeout(Duration::from_secs(3)).expect("replacement should end the wait").is_err());
        assert_eq!(health::scan().recovered(&dock), None);
        let after = tell("state");
        assert_eq!(state(&after, "enp3s0")["activations"], 1);
        assert_eq!(state(&after, "enp3s0")["deactivations"], 0);
        assert_eq!(after["checks"], 0);
    });
}

#[test]
fn an_accepted_renewal_does_not_prove_the_route_came_back() {
    isolated(&["--dock"], || {
        let previous = ethernet_problem("dock missing-route");
        let request = previous.request().unwrap();
        let local = previous.local.as_ref().unwrap();
        let before = tell("dock stuck");
        health::renew(&request).unwrap();
        let after = tell("state");
        assert_ne!(state(&before, "enp3s0")["active"], state(&after, "enp3s0")["active"]);
        assert_eq!(state(&after, "enp3s0")["activations"], 1);
        let still = health::scan();
        assert_eq!(still.recovered(local), Some(false));
        let again = still.problem(&local.path).unwrap().request().unwrap();
        assert_ne!(request.incident, again.incident, "new activation");
        tell("dock accept");
        health::renew(&again).unwrap();
        assert_eq!(health::scan().recovered(local), Some(true));
        tell("dock replace");
        assert_eq!(health::scan().recovered(local), None);
    });
}

fn ethernet_problem(what: &str) -> health::Problem {
    tell(what);
    health::scan().problems.into_iter().find(|p| p.local.as_ref().is_some_and(|d| d.interface == "enp3s0")).expect("a dock diagnosis")
}

#[test]
fn the_watch_recovers_a_missed_primary_change_on_the_same_owner() {
    isolated(&["--dock"], || {
        let (tx, rx) = mpsc::channel();
        network::watch_links(move |links| {
            let _ = tx.send(links);
        })
        .unwrap();
        seen(&rx, "the dock", |l| l.primary == Some(Kind::Ethernet));

        tell("dock no-reply");
        let back = rx.recv_timeout(Duration::from_secs(10)).expect("Wi-Fi without another signal");
        assert!(back.health.available);
        assert_eq!(back.primary, Some(Kind::Wifi));
        let reads = tell("state")["applied_reads"].clone();
        assert!(matches!(rx.recv_timeout(Duration::from_millis(1200)), Err(mpsc::RecvTimeoutError::Timeout)));
        let after = tell("state");
        assert_eq!(after["applied_reads"], reads, "the watcher kept retrying after recovery");
        assert_eq!(after["checks"], 0);
    });
}

#[test]
fn a_denied_read_waits_for_the_next_link_change() {
    isolated(&["--dock"], || {
        let (tx, rx) = mpsc::channel();
        network::watch_links(move |links| {
            let _ = tx.send(links);
        })
        .unwrap();
        seen(&rx, "the dock", |l| l.primary == Some(Kind::Ethernet));
        let reads = tell("state")["applied_reads"].clone();
        tell("dock denied");
        assert!(matches!(rx.recv_timeout(Duration::from_millis(1200)), Err(mpsc::RecvTimeoutError::Timeout)));
        let refused = tell("state");
        assert_eq!(refused["device_error"], false, "the watcher never made its first read");
        assert_eq!(refused["applied_reads"], reads, "a denial was retried");
        tell("dock conflict");
        seen(&rx, "a new incident", |l| l.health.problems.iter().any(|p| p.issue == Issue::SelfConflict));
        assert_eq!(tell("state")["checks"], 0);
    });
}

#[test]
fn the_watch_catches_the_speed_negotiated_during_a_dock_reattach() {
    isolated(&["--dock"], || {
        let (tx, rx) = mpsc::channel();
        network::watch_links(move |links| {
            let _ = tx.send(links);
        })
        .unwrap();
        let dock = seen(&rx, "the dock", |l| l.primary == Some(Kind::Ethernet));
        assert_eq!(dock.wired.unwrap().speed, Some(1000));
        tell("dock unplug");
        seen(&rx, "the dock was removed", |l| l.primary == Some(Kind::Wifi) && l.wired.is_none());
        tell("dock negotiating");
        let back = seen(&rx, "the dock returned", |l| l.primary == Some(Kind::Ethernet));
        let speed = network::links().unwrap().wired.unwrap().speed;
        assert_eq!(speed, Some(2500));
        if back.wired.unwrap().speed != speed {
            seen(&rx, "the newly negotiated link speed", |l| l.wired.as_ref().is_some_and(|w| w.speed == speed));
        }
        assert_eq!(tell("state")["checks"], 0);
    });
}

#[test]
fn a_busy_watch_follows_a_dock_removed_before_or_added_after_a_signal_batch() {
    isolated(&["--dock"], || {
        let address = std::env::var("OLO_NM_BUS").unwrap();
        let control = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().method_timeout(Duration::from_secs(5)).build().unwrap();
        let burst = || {
            // Reuse the private connection to deliver a backlog of Wi-Fi
            // readings while the consumer is handling the previous change.
            for i in 0..384 {
                let what = if i % 2 == 0 { "strength 23" } else { "strength 24" };
                control.call_method(Some("org.freedesktop.NetworkManager"), "/org/olo/NmFake", Some("org.olo.NmFake"), "Tell", &(what,)).unwrap();
            }
        };
        let (tx, rx) = mpsc::channel();
        let (resume, ready) = mpsc::channel::<()>();
        network::watch_links(move |links| {
            let _ = tx.send(links);
            assert_ne!(ready.recv_timeout(Duration::from_secs(20)), Err(mpsc::RecvTimeoutError::Timeout));
        })
        .unwrap();
        seen(&rx, "the dock", |l| l.primary == Some(Kind::Ethernet));
        tell("dock unplug");
        burst();
        resume.send(()).unwrap();
        let wifi = rx.recv_timeout(Duration::from_secs(10)).expect("dock removal during Wi-Fi updates");
        assert_eq!(wifi.primary, Some(Kind::Wifi));
        assert!(wifi.wired.is_none());
        assert_eq!(wifi.wifi.unwrap().strength, 24);

        burst();
        tell("dock replug");
        drop(resume);
        seen(&rx, "the dock returned at the end of the batch", |l| l.primary == Some(Kind::Ethernet));
        assert_eq!(tell("state")["checks"], 0);
    });
}

#[test]
fn the_watch_reports_initial_absence_and_follows_a_replacement_without_polling() {
    isolated(&[], || {
        let (tx, rx) = mpsc::channel();
        let (started, following) = mpsc::channel();
        std::thread::spawn(move || {
            let watching = network::follow_links(
                move |value| {
                    let _ = tx.send(value);
                },
                std::thread::sleep,
                |_| {},
            );
            let _ = started.send(watching);
        });
        let request = |stage: &str| {
            std::fs::File::create_new(Path::new(&std::env::var_os("HOME").unwrap()).join(stage)).unwrap();
        };
        let down = |l: &network::Links| !l.health.available && l.primary.is_none() && l.wifi.is_none() && l.wired.is_none();
        seen(&rx, "initially unavailable NetworkManager", down);
        request("start");
        following.recv_timeout(Duration::from_secs(10)).expect("follow_links did not return once subscribed").unwrap();
        seen(&rx, "the first owner", |l| l.health.available && l.primary == Some(Kind::Ethernet));

        let reads = tell("state")["applied_reads"].clone();
        assert!(matches!(rx.recv_timeout(Duration::from_millis(320)), Err(mpsc::RecvTimeoutError::Timeout)), "a quiet link produced more updates");
        assert_eq!(tell("state")["applied_reads"], reads, "a quiet link was scanned again");
        tell("dock conflict");
        let hit = seen(&rx, "loss of the dock route", |l| !l.health.problems.is_empty());
        let [first] = hit.health.problems.as_slice() else { panic!("expected a single incident") };
        assert_eq!(first.issue, Issue::SelfConflict);
        tell("dock failover");
        let next = seen(&rx, "Wi-Fi took over", |l| l.primary == Some(Kind::Wifi));
        let [problem] = next.health.problems.as_slice() else { panic!("failover must retain the one incident") };
        assert_eq!(problem.incident, first.incident);

        // The panel can still be filling in the saved profile when the
        // service restarts and gives the same paths to a new set of links.
        let status = network::status().unwrap();
        let profiles = observed::Profiles::for_status(&status).unwrap();
        let path = status.devices.iter().find(|d| d.kind == Kind::Ethernet).unwrap().path.as_str();
        let profile = profiles.profile_of(path).unwrap().unwrap();
        profiles.addressing(&profile).unwrap();

        request("stop");
        seen(&rx, "loss of NetworkManager and its old links", down);
        request("restart");
        let back = seen(&rx, "the replacement service", |l| l.health.available && l.primary == Some(Kind::Ethernet));
        assert!(back.health.problems.is_empty());
        assert!(profiles.addressing(&profile).is_err(), "the old panel read reached the replacement");
        let current = observed::Profiles::for_status(&network::status().unwrap()).unwrap();
        current.addressing(&profile).unwrap();
        tell("dock prefer-wifi");
        seen(&rx, "the replacement's own primary change", |l| l.primary == Some(Kind::Wifi));
        assert_eq!(tell("state")["checks"], 0);
    });
}

fn submit(request: &Value) -> Value {
    use std::io::{Read, Write};

    let mut command = Command::new(env!("CARGO_BIN_EXE_olo-net-admin"));
    // The test child has only its private bus and disposable settings.
    let mut helper = Process(command.arg("serve").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
    writeln!(helper.0.stdin.take().unwrap(), "{request}").unwrap();
    let output = helper.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        output.take(16 * 1024).read_to_end(&mut bytes).unwrap();
        let _ = tx.send(bytes);
    });
    let bytes = rx.recv_timeout(GUARD / 4).expect("private network helper never replied");
    serde_json::from_slice(&bytes).unwrap()
}

/// The helper can receive a profile request after the administrator prompt.
/// A replacement can have both the original device path and the same profile.
#[test]
fn a_delayed_profile_change_cannot_reach_a_replacement_dock() {
    use serde_json::json;

    isolated(&["--dock"], || {
        let start = observed::current().unwrap();
        let old = device(&start, "enp3s0");
        let path = old.device.path.as_str();
        let profile = old.profile.as_deref().unwrap();
        let saved = network::profile_addressing(profile).unwrap();
        let edit = network::Addressing { mtu: 1468, ..saved.clone() };
        assert_ne!(edit, saved);
        let identity = observed::WiredProfile::find(&start.devices, path, profile).unwrap();
        let request = json!({"checked_profile": {"device": path, "profile": profile, "ipv4": edit, "identity": identity}});
        let now = current("dock replace");
        let new = device(&now, "enp3s0");
        assert_eq!(old.device.path, new.device.path);
        assert_eq!(old.profile, new.profile);
        assert_ne!(old.permanent_mac, new.permanent_mac);
        let reply = submit(&request);
        assert_eq!(network::profile_addressing(profile).unwrap(), saved, "The replacement's profile changed");
        assert_eq!(state(&tell("state"), "enp3s0")["reapplied"], 0);
        assert!(reply["error"].is_string(), "{reply}");

        let restored = current("dock replace");
        assert_eq!(device(&restored, "enp3s0").permanent_mac, old.permanent_mac);
        let mut wrong_profile = request.clone();
        wrong_profile["checked_profile"]["identity"]["uuid"] = json!("33333333-3333-3333-3333-333333333333");
        assert!(submit(&wrong_profile)["error"].is_string());
        assert_eq!(network::profile_addressing(profile).unwrap(), saved);
        assert_eq!(submit(&request), json!({"ok": true}));
        assert_eq!(network::profile_addressing(profile).unwrap(), edit);
        assert_eq!(state(&tell("state"), "enp3s0")["reapplied"], 1);

        // The pre-upgrade client can still edit its saved connection.
        assert_eq!(submit(&json!({"profile": {"device": path, "profile": profile, "ipv4": saved}})), json!({"ok": true}));
        assert_eq!(network::profile_addressing(profile).unwrap(), saved);
    });
}

#[test]
fn an_mtu_edit_cannot_discard_a_stored_ipv4_alias() {
    use serde_json::json;
    use std::collections::HashMap;
    use zvariant::Value as Z;

    isolated(&["--dock"], || {
        let start = observed::current().unwrap();
        let dock = device(&start, "enp3s0");
        let path = &dock.device.path;
        let profile = dock.profile.as_deref().unwrap();
        let identity = observed::WiredProfile::find(&start.devices, path, profile).unwrap();
        for parallel in [false, true] {
            // Prepare an existing profile on a private bus. The current
            // interface name differs from the name on the alias file.
            tell("wired filename /custom/opaque");
            network::update_profile(profile, |s| {
                let ip = s.get_mut("ipv4").unwrap();
                let address = |a: &str| HashMap::from([("address", Z::from(a.to_owned())), ("prefix", Z::from(24u32))]);
                let mut rows = vec![address("192.0.2.2"), address("192.0.2.3")];
                if parallel {
                    ip.insert("address-labels".into(), Z::from(vec!["", "usb-dock:1"]).try_to_owned().unwrap());
                } else {
                    rows[1].insert("label", Z::from("usb-dock:1"));
                }
                ip.insert("address-data".into(), Z::from(rows).try_to_owned().unwrap());
                Ok(())
            })
            .unwrap();
            let saved = network::profile_settings(profile).unwrap();
            let before = network::addressing_of(&saved);
            let edit = network::Addressing { mtu: if parallel { 1470 } else { 1460 }, ..before.clone() };
            let current = json!({"edited_profile":{"device":path, "profile":profile, "owner":start.owner, "before":before, "identity":identity, "ipv4":edit}});
            let prior = tell("wired filename /etc/sysconfig/network-scripts/ifcfg-usb-dock");
            for request in [&current, &json!({"checked_profile":{"device":path,"profile":profile,"identity":identity,"ipv4":edit}}), &json!({"profile":{"profile":profile,"device":path,"ipv4":edit}})]
            {
                let reply = submit(request);
                assert!(reply["error"].as_str().is_some_and(|s| s.contains("IPv4 address label")), "{reply}");
            }
            let mut config = olo_system::netconf::NetConf::default();
            config.dns.searches = vec!["studio.test".into()];
            let file = olo_system::netconf::path();
            let original = std::fs::read(&file).ok();
            let response = submit(&json!({"conf": config}));
            assert!(response["error"].as_str().is_some_and(|s| s.contains("IPv4 address label")), "{response}");
            assert_eq!(std::fs::read(file).ok(), original);

            let after = tell("state");
            assert_eq!(after["update2_calls"], prior["update2_calls"]);
            assert_eq!(state(&after, "enp3s0")["reapplied"], state(&prior, "enp3s0")["reapplied"]);
            assert_eq!(network::profile_settings(profile).unwrap(), saved);

            // A storage path unrelated to ifcfg-rh is not evidence of this loss.
            tell("wired filename /custom/opaque");
            assert_eq!(submit(&current), json!({"ok":true}));
            assert_eq!(network::profile_addressing(profile).unwrap(), edit);
            let kept = network::profile_settings(profile).unwrap();
            let rows = Vec::<HashMap<String, zvariant::OwnedValue>>::try_from(kept["ipv4"]["address-data"].clone()).unwrap();
            assert_eq!(<&str>::try_from(&rows[1]["label"]).unwrap(), "usb-dock:1");
        }
    });
}

#[test]
fn search_domains_wait_for_all_profiles_before_saving_any_changes() {
    use olo_system::netconf::{self, Dns, NetConf};
    use serde_json::json;

    isolated(&["--dock"], || {
        let start = observed::current().unwrap();
        let config = NetConf { dns: Dns { searches: vec!["studio.test".into()], ..Default::default() }, ..Default::default() };
        let request = json!({"conf": config});
        let file = netconf::path();
        let original = std::fs::read(&file).ok();
        let before = tell("wired settings-timeout");
        let reply = submit(&request);
        assert!(reply["error"].is_string(), "{reply}");
        assert_eq!(std::fs::read(&file).ok(), original);
        let after = tell("wired settings-ready");
        assert_eq!(after["update2_calls"], before["update2_calls"]);

        // Writing the file on the failed attempt would make the helper
        // skip this retry because the saved search list already matched.
        assert_eq!(submit(&request), json!({"ok": true}));
        assert_eq!(NetConf::read(), config);
        for name in ["enp3s0", "wlan0"] {
            let profile = device(&start, name).profile.as_deref().unwrap();
            let saved = network::profile_settings(profile).unwrap();
            for family in ["ipv4", "ipv6"] {
                assert_eq!(Vec::<String>::try_from(saved[family]["dns-search"].clone()).unwrap(), config.dns.searches);
            }
        }
    });
}

#[test]
fn search_domains_skip_a_link_that_another_program_took_over() {
    isolated(&["--dock"], || {
        let start = observed::current().unwrap();
        let wired = device(&start, "enp3s0").profile.as_deref().unwrap();
        let wifi = device(&start, "wlan0").profile.as_deref().unwrap();
        let before = network::profile_settings(wired).unwrap();
        let apply = network::prepare_profile_searches(&[], &["studio.test".into()]).unwrap();
        tell("wired external");
        apply().unwrap();
        assert_eq!(network::profile_settings(wired).unwrap(), before);
        let saved = network::profile_settings(wifi).unwrap();
        assert_eq!(Vec::<String>::try_from(saved["ipv4"]["dns-search"].clone()).unwrap(), ["studio.test"]);
    });
}

#[test]
fn search_domains_keep_the_labels_on_secondary_addresses() {
    use std::collections::HashMap;
    use zvariant::Value as Z;

    isolated(&["--dock"], || {
        let start = observed::current().unwrap();
        let profile = device(&start, "enp3s0").profile.as_deref().unwrap();
        tell("wired filename /etc/sysconfig/network-scripts/ifcfg-enp3s0");
        network::update_profile(profile, |settings| {
            let ip = settings.get_mut("ipv4").unwrap();
            let row = |address: &str| HashMap::from([("address", Z::from(address.to_owned())), ("prefix", Z::from(24u32))]);
            let old = |last| vec![u32::from_ne_bytes([192, 0, 2, last]), 24, 0];
            let mut rows = vec![row("192.0.2.2"), row("192.0.2.3")];
            rows[1].insert("label", Z::from("enp3s0:1"));
            ip.insert("addresses".into(), Z::from(vec![old(2), old(3)]).try_to_owned().unwrap());
            ip.insert("address-data".into(), Z::from(rows).try_to_owned().unwrap());
            Ok(())
        })
        .unwrap();
        network::set_profile_searches(&[], &["studio.test".into()]).unwrap();
        let saved = network::profile_settings(profile).unwrap();
        let ip = &saved["ipv4"];
        assert_eq!(Vec::<String>::try_from(ip["dns-search"].clone()).unwrap(), ["studio.test"]);
        assert!(!ip.contains_key("addresses"), "NetworkManager gives legacy rows precedence over address-data");
        let rows = Vec::<HashMap<String, zvariant::OwnedValue>>::try_from(ip["address-data"].clone()).unwrap();
        assert_eq!(<&str>::try_from(&rows[1]["address"]).unwrap(), "192.0.2.3");
        assert_eq!(<&str>::try_from(&rows[1]["label"]).unwrap(), "enp3s0:1");
    });
}

/// DNS and MTU edits must preserve the rest of the saved connection, even
/// when the panel cannot represent every address or IPv6 method.
#[test]
fn ethernet_rechecks_saved_settings_before_writing_only_the_edited_fields() {
    use serde_json::json;
    use std::collections::HashMap;
    use zvariant::Value as Z;

    isolated(&["--dock"], || {
        let start = observed::current().unwrap();
        let dock = device(&start, "enp3s0");
        let path = &dock.device.path;
        let profile = dock.profile.as_deref().unwrap();
        let identity = observed::WiredProfile::find(&start.devices, path, profile).unwrap();
        let request = |before: &network::Addressing, edit: &network::Addressing| json!({"edited_profile": {"device": path, "profile": profile, "identity": identity, "owner": start.owner, "before": before, "ipv4": edit}});
        tell("wired filename /etc/sysconfig/network-scripts/ifcfg-enp3s0");
        let initial = network::Addressing { manual: true, address: "10.64.8.20/23".into(), gateway: "10.64.8.1".into(), dns: vec!["192.0.2.2".into()], ipv6: network::Ipv6::Off, mtu: 1412 };
        network::update_profile(profile, |settings| {
            network::set_addressing_in(settings, &initial)?;
            let address =
                |ip: &str, label: &str| HashMap::from([("address".to_owned(), Z::from(ip.to_owned())), ("prefix".to_owned(), Z::from(23u32)), ("label".to_owned(), Z::from(label.to_owned()))]);
            let ip = settings.get_mut("ipv4").unwrap();
            let addresses = vec![address("10.64.8.20", "enp3s0:1"), address("10.64.8.21", "enp3s0:2")];
            ip.insert("address-data".into(), Z::from(addresses).try_to_owned().unwrap());
            ip.insert("dns-options".into(), Z::from(vec!["rotate"]).try_to_owned().unwrap());
            settings.get_mut("ipv6").unwrap().insert("method".into(), Z::from("ignore").try_to_owned().unwrap());
            Ok(())
        })
        .unwrap();

        let saved = network::profile_settings(profile).unwrap();
        assert_eq!(network::addressing_of(&saved), initial);
        let dns_edit = network::Addressing { dns: vec!["192.0.2.53".into()], ..initial.clone() };
        let old = request(&initial, &dns_edit);
        let mut missing = old.clone();
        missing["edited_profile"].as_object_mut().unwrap().remove("before");
        let mut stale = old.clone();
        stale["edited_profile"]["owner"] = json!(":1.999999");
        for refused in [missing, stale] {
            assert!(submit(&refused)["error"].is_string());
            assert_eq!(network::profile_settings(profile).unwrap(), saved);
        }
        let profiles = observed::Profiles::for_status(&network::status().unwrap()).unwrap();
        tell("wired settings-timeout");
        assert!(profiles.addressing(profile).is_err());
        assert!(submit(&old)["error"].is_string());
        tell("wired settings-ready");
        assert_eq!(network::profile_settings(profile).unwrap(), saved);

        // A different editor saves a new MTU while approval is pending.
        network::update_profile(profile, |settings| {
            settings.get_mut("802-3-ethernet").unwrap().insert("mtu".into(), 1432u32.into());
            Ok(())
        })
        .unwrap();
        let mut current = network::profile_settings(profile).unwrap();
        assert!(submit(&old)["error"].is_string());
        assert_eq!(network::profile_settings(profile).unwrap(), current);
        assert_eq!(state(&tell("state"), "enp3s0")["reapplied"], 0);

        let before = network::addressing_of(&current);
        let dns_only = network::Addressing { mtu: 1432, ..dns_edit };
        assert_eq!(submit(&request(&before, &dns_only)), json!({"ok": true}));
        let mut after = network::profile_settings(profile).unwrap();
        assert_eq!(network::addressing_of(&after), dns_only);
        for settings in [&mut current, &mut after] {
            settings.get_mut("ipv4").unwrap().remove("dns");
        }
        assert_eq!(after, current, "The DNS edit also changed other settings");

        // NetworkManager can return both formats. Sending the old one back
        // would override the new router, even with a separate gateway key.
        network::update_profile(profile, |settings| {
            let ip = |last| u32::from_ne_bytes([10, 64, 8, last]);
            let legacy = vec![vec![ip(20), 23, ip(1)], vec![ip(21), 23, 0]];
            settings.get_mut("ipv4").unwrap().insert("addresses".into(), Z::from(legacy).try_to_owned().unwrap());
            Ok(())
        })
        .unwrap();
        let mut expected = network::profile_settings(profile).unwrap();
        let before = network::addressing_of(&expected);
        let router_only = network::Addressing { gateway: "10.64.8.254".into(), ..before.clone() };
        assert_eq!(submit(&request(&before, &router_only)), json!({"ok": true}));
        let ip = expected.get_mut("ipv4").unwrap();
        let legacy = ip.remove("addresses").unwrap();
        ip.insert("gateway".into(), Z::from("10.64.8.254").try_to_owned().unwrap());
        assert_eq!(network::profile_settings(profile).unwrap(), expected, "The router edit lost address metadata or kept the old router");

        // Without the detailed rows the panel can still display the first
        // address and router. Editing either would risk losing the rest.
        network::update_profile(profile, |settings| {
            let ip = settings.get_mut("ipv4").unwrap();
            ip.remove("address-data");
            ip.remove("gateway");
            ip.insert("addresses".into(), legacy);
            Ok(())
        })
        .unwrap();
        let old_format = network::profile_settings(profile).unwrap();
        let shown = network::addressing_of(&old_format);
        assert_eq!(shown.address, "10.64.8.20/23");
        assert_eq!(shown.gateway, "10.64.8.1");
        let calls = tell("state")["update2_calls"].as_u64().unwrap();
        for edit in [network::Addressing { gateway: "10.64.8.254".into(), ..shown.clone() }, network::Addressing { address: "10.64.8.22/23".into(), ..shown.clone() }] {
            assert_eq!(submit(&request(&shown, &edit)), json!({"error": network::LEGACY_ADDRESSES}));
            assert_eq!(network::profile_settings(profile).unwrap(), old_format);
            let counts = tell("state");
            assert_eq!(counts["update2_calls"], calls);
            assert_eq!(state(&counts, "enp3s0")["reapplied"], 2);
        }

        // A DHCP profile can have extra addresses and a router of its own.
        network::update_profile(profile, |settings| {
            *settings = expected;
            settings.get_mut("ipv4").unwrap().insert("method".into(), Z::from("auto").try_to_owned().unwrap());
            Ok(())
        })
        .unwrap();
        let mut expected = network::profile_settings(profile).unwrap();
        let dhcp = network::addressing_of(&expected);
        assert!(!dhcp.manual);
        let mtu_only = network::Addressing { mtu: 1460, ..dhcp.clone() };
        assert_eq!(submit(&request(&dhcp, &mtu_only)), json!({"ok": true}));
        expected.get_mut("802-3-ethernet").unwrap().insert("mtu".into(), 1460u32.into());
        assert_eq!(network::profile_settings(profile).unwrap(), expected);
        assert_eq!(state(&tell("state"), "enp3s0")["reapplied"], 3);

        // A pre-upgrade panel can still submit its edit to a new helper.
        // It cannot display the extra addresses on this DHCP profile.
        // NetworkManager may also send labels as a parallel array.
        network::update_profile(profile, |settings| {
            let ip = settings.get_mut("ipv4").unwrap();
            let mut rows = Vec::<HashMap<String, zvariant::OwnedValue>>::try_from(ip.remove("address-data").unwrap()).unwrap();
            for row in &mut rows {
                row.remove("label");
            }
            ip.insert("address-data".into(), Z::from(rows).try_to_owned().unwrap());
            ip.insert("address-labels".into(), Z::from(vec!["enp3s0:1", "enp3s0:2"]).try_to_owned().unwrap());
            Ok(())
        })
        .unwrap();
        let older = network::Addressing { mtu: 1472, ..mtu_only };
        let checked = json!({"checked_profile": {"device": path, "profile": profile, "identity": identity, "ipv4": older}});
        assert_eq!(submit(&checked), json!({"ok": true}));
        expected.get_mut("802-3-ethernet").unwrap().insert("mtu".into(), 1472u32.into());
        assert_eq!(network::profile_settings(profile).unwrap(), expected, "the older MTU edit lost address labels or other saved fields");

        let dns = network::Addressing { dns: vec!["192.0.2.54".into()], ..older };
        assert_eq!(submit(&json!({"profile": {"device": path, "profile": profile, "ipv4": dns}})), json!({"ok": true}));
        expected.get_mut("ipv4").unwrap().insert("dns".into(), Z::from(vec![u32::from_ne_bytes([192, 0, 2, 54])]).try_to_owned().unwrap());
        assert_eq!(network::profile_settings(profile).unwrap(), expected, "the older DNS edit changed the address list or router");
    });
}

#[test]
fn device_byte_counters_do_not_reread_connections() {
    isolated(&["--dock"], || {
        let (tx, rx) = mpsc::channel();
        network::watch_links(move |links| {
            let _ = tx.send(links);
        })
        .unwrap();
        seen(&rx, "the dock", |l| l.primary == Some(Kind::Ethernet));
        let reads = tell("state")["applied_reads"].clone();
        tell("dock counters");
        tell("strength 23");
        seen(&rx, "a later Wi-Fi strength", |l| l.wifi.as_ref().is_some_and(|w| w.strength == 23));
        let after = tell("state");
        assert_eq!(after["applied_reads"], reads, "traffic counters triggered a full snapshot");
        assert_eq!(after["checks"], 0);
    });
}

#[test]
fn route_changes_without_a_journal_survive_a_new_reader_but_not_a_replacement_dock() {
    isolated(&["--dock"], || {
        let (tx, rx) = mpsc::channel();
        network::watch_links(move |links| {
            let _ = tx.send(links);
        })
        .unwrap();
        let healthy = |l: &network::Links| l.primary == Some(Kind::Ethernet) && l.health.devices.iter().any(|d| d.device.interface == "enp3s0" && d.v4.default == Some(true));
        seen(&rx, "initial wired route", healthy);
        // A local-only profile may intentionally have no default route.
        tell("dock local-only");
        seen(&rx, "local-only profile", |l| l.health.devices.iter().any(|d| d.v4.never_default == Some(true)));
        tell("dock healthy");
        seen(&rx, "normal profile", healthy);
        for count in 1..=7 {
            tell("dock route-drop");
            let loss = seen(&rx, "active lease lost its route", |l| l.health.problems.iter().any(|p| p.current && matches!(p.issue, Issue::MissingRoute | Issue::RepeatedLoss)));
            let current = &loss.health.problems[0];
            assert!(current.current);
            // The display can use user-local history. Only NetworkManager
            // evidence and the real current lease can authorize renewal.
            let request = current.request().expect("renew this lease");
            assert_eq!(request.action, Action::Renew);
            assert_eq!(health::recheck(&request).unwrap().local, current.local);
            tell("dock healthy");
            let back = seen(&rx, "restored default route", healthy);
            let view = health::scan();
            let prior = view.problems.iter().find(|p| p.issue == Issue::RepeatedLoss);
            if count == 1 {
                assert!(prior.is_none(), "a healthy profile switch was misreported");
            } else {
                let history = prior.expect("a fresh reader should see the repeated losses");
                assert!(!history.current && history.action.is_none());
                assert_eq!(history.times_ms.len(), count.min(6));
                assert!(back.health.problems.contains(history));
            }
        }
        // Stale records must be harmless to the next boot even if an
        // environment has retained its old runtime directory.
        let boot = std::path::PathBuf::from(std::env::var_os("OLO_NET_ROOT").unwrap()).join("proc/sys/kernel/random/boot_id");
        std::fs::create_dir_all(boot.parent().unwrap()).unwrap();
        let original = std::fs::read(&boot).ok();
        std::fs::write(&boot, "fixture-next-boot").unwrap();
        assert!(!health::scan().problems.iter().any(|p| p.issue == Issue::RepeatedLoss));
        if let Some(value) = original {
            std::fs::write(&boot, value).unwrap();
        } else {
            std::fs::remove_file(&boot).unwrap();
        }
        assert!(health::scan().problems.iter().any(|p| p.issue == Issue::RepeatedLoss));
        tell("dock replace");
        assert!(!health::scan().problems.iter().any(|p| p.issue == Issue::RepeatedLoss));
        assert_eq!(tell("state")["checks"], 0);
    });
}

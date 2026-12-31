//! The same Network panel stays open while NetworkManager changes the primary,
//! loses a dock or returns an interface under a new path.

use super::*;
use nm::{
    health::{Adapter, Confidence, Endpoint, Health},
    observed::{Family, ObservedDevice},
};
use olo_kit::{
    WindowHandle,
    lint::{Lint, nodes, settle},
};

#[path = "../../../../../tools/dev/test_dir.rs"]
mod test_dir;

fn adapter(name: &str, kind: Kind, octet: u8) -> ObservedDevice {
    let mut device = fake_status().devices.remove(0);
    device.kind = kind;
    device.path = format!("/fake/{name}");
    device.interface = name.into();
    device.state = 100;
    device.connection = Some(if kind == Kind::Wifi { "Olo Home" } else { "Desk" }.into());
    device.addresses = vec![format!("10.64.8.{octet}/23")];
    device.gateway = Some("10.64.8.1".into());
    device.hw_address = format!("02:00:00:00:01:{octet:02x}");
    ObservedDevice {
        active: Some(format!("/active/{name}")),
        profile: Some(format!("/profiles/{name}")),
        uuid: Some(format!("00000000-0000-0000-0000-{octet:012}")),
        current_mac: Some(device.hw_address.clone()),
        permanent_mac: Some(device.hw_address.clone()),
        physical: Some(true),
        managed: Some(true),
        udi: None,
        driver: None,
        flags: None,
        v4: Family {
            addresses: device.addresses.clone(),
            gateway: device.gateway.clone(),
            default: Some(true),
            metric: Some(if kind == Kind::Wifi { 600 } else { 100 }),
            connectivity: Some(4),
            dhcp: Some(true),
            method: Some("auto".into()),
            ..Default::default()
        },
        v6: Family::default(),
        device,
        complex: false,
        ssid: None,
        ap: None,
        strength: None,
        last_scan: None,
    }
}

fn snapshot(devices: Vec<ObservedDevice>, primary: Option<&str>) -> Shared {
    let mut status = fake_status();
    status.devices = devices.iter().map(|d| d.device.clone()).collect();
    let extra =
        Extra { ipv4: devices.iter().filter(|d| d.device.kind == Kind::Ethernet).map(|d| (d.device.path.clone(), d.profile.clone(), Some(nm::Addressing::default()))).collect(), ..Extra::default() };
    status.health = Arc::new(Health { primary: primary.map(|name| format!("/fake/{name}")), order: extra.conf.order.clone(), devices, available: true, ..Health::default() });
    Shared { status: Some(Ok(status)), extra, ..Shared::default() }
}

fn show(section: &str, snapshot: Shared) -> (WindowHandle<PanelView>, std::sync::mpsc::Receiver<Request>) {
    // Each locale test runs in a private process. Record actions instead of
    // starting a program or changing settings.
    static LINK: OnceLock<Link> = OnceLock::new();
    let (tx, requests) = channel();
    let link = LINK.get_or_init(|| Link { tx, shared: Arc::new(Mutex::new(snapshot)) });
    (network_window(section, link), requests)
}

fn update(window: &WindowHandle<PanelView>, snapshot: Shared) {
    window.update(move |v, cx| {
        *state_of(v).unwrap().link.shared.lock().unwrap() = snapshot;
        cx.invalidate();
    });
    settle(window);
}

fn names(window: &WindowHandle<PanelView>, role: &str) -> Vec<String> {
    nodes(window).into_iter().filter(|n| n.role == role).filter_map(|n| n.name.as_deref().map(str::to_owned)).collect()
}

#[test]
fn service_order_follows_the_primary_and_keeps_unapplied_moves() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let wired = adapter("enp3s0", Kind::Ethernet, 20);
        let wifi = adapter("wlan0", Kind::Wifi, 42);
        let links = || vec![wired.clone(), wifi.clone()];
        let (window, requests) = show("Service Order", snapshot(links(), Some("wlan0")));
        let rows = || names(&window, "Row");
        assert!(rows()[1].contains("In use") && !rows()[0].contains("In use"), "{:?}", rows());
        crate::lint::click(&window, "Row", "Ethernet");
        crate::lint::click(&window, "Button", "Move Down");
        update(&window, snapshot(links(), Some("enp3s0")));
        assert!(rows()[0].contains("Wi-Fi") && !rows()[0].contains("In use"), "{:?}", rows());
        assert!(rows()[1].contains("In use") && rows()[1].contains("Ethernet"));
        check_fields(&window, "Apply", None);

        // A remembered IPv4 gateway can outlive the actual route. The
        // same Ethernet device can still have a working IPv6 default.
        let mut no_route = links();
        no_route[0].v4.default = Some(false);
        update(&window, snapshot(no_route.clone(), Some("enp3s0")));
        assert!(rows().iter().all(|row| !row.contains("In use")), "{:?}", rows());
        no_route[0].v6.default = Some(true);
        no_route[0].v6.gateway = Some("fe80::1".into());
        update(&window, snapshot(no_route, Some("enp3s0")));
        assert!(rows()[1].contains("In use") && rows()[1].contains("Ethernet"));
        check_fields(&window, "Apply", None);

        let mut down = snapshot(links(), Some("wlan0"));
        let status = down.status.as_mut().unwrap().as_mut().unwrap();
        let id = "network-000000000000000000000001";
        let health = Arc::make_mut(&mut status.health);
        health.connectivity = Some(4);
        for d in &mut health.devices {
            d.v4.never_default = Some(false);
            d.v4.ignore_auto_routes = Some(false);
            d.v4.policy_routing = Some(false);
            d.v4.lease_router = d.v4.gateway.clone();
            d.v6.default = Some(false);
        }
        let lost = &mut health.devices[0];
        lost.v4.default = Some(false);
        lost.v4.metric = None;
        lost.v4.gateway = None;
        lost.device.gateway = None;
        lost.v4.connectivity = Some(3);
        status.devices[0].gateway = None;
        health.problems.push(Problem {
            id: id.into(),
            incident: "dock".into(),
            issue: Issue::MissingRoute,
            confidence: Confidence::Confirmed,
            current: true,
            local: Some(Endpoint {
                adapter: Adapter::Ethernet,
                interface: "enp3s0".into(),
                path: wired.device.path.clone(),
                ifindex: 2,
                current_mac: wired.current_mac.clone(),
                permanent_mac: wired.permanent_mac.clone(),
                addresses: wired.v4.addresses.clone(),
                gateway: None,
                metric: None,
                arp_ignore: None,
                arp_announce: None,
            }),
            peer: None,
            address: None,
            conflict_mac: None,
            times_ms: vec![],
            dhcp: true,
            action: None,
        });
        let handoff = status.clone();
        update(&window, down);
        assert!(rows()[1].contains("No default route"));
        let note = "Olo is using Wi-Fi. Ethernet (enp3s0) has no default route.";
        let labels = || names(&window, "Label");
        assert!(labels().iter().any(|line| line == note), "{:?}", labels());
        crate::lint::click(&window, "Button", "Open Doctor…");
        assert!(requests.try_iter().any(|r| matches!(r, Request::Doctor { id: target, incident } if target == id && incident == "dock")));
        // The primary check still follows NetworkManager. Only explain a
        // switch when the route evidence supports it.
        let alternatives: [fn(&mut Health); 6] = [
            |h| h.primary = None,
            |h| h.complex = true,
            |h| h.devices[0].v6.default = None,
            |h| {
                h.devices[0].v6.default = Some(true);
                h.devices[0].v6.connectivity = Some(4);
            },
            |h| h.devices[1].v4.connectivity = Some(3),
            |h| h.devices.push(adapter("enp4s0", Kind::Ethernet, 21)),
        ];
        for change in alternatives {
            let mut alternate = handoff.clone();
            let health = Arc::make_mut(&mut alternate.health);
            change(health);
            alternate.devices = health.devices.iter().map(|d| d.device.clone()).collect();
            update(&window, Shared { status: Some(Ok(alternate)), ..Shared::default() });
            assert!(!labels().iter().any(|line| line == note));
            assert!(labels().iter().any(|line| line == "Ethernet (enp3s0) got an address from DHCP but has no default route."), "{:?}", labels());
        }
        update(&window, snapshot(links(), None));
        assert!(!rows().iter().any(|row| row.contains("In use")));
        assert!(!names(&window, "Button").iter().any(|b| b == "Open Doctor…"));
        assert!(rows()[0].contains("Wi-Fi"));
        window.close();
    });
}

#[test]
fn ethernet_keeps_edits_only_for_the_same_dock_and_connection() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let mut a = adapter("enp3s0", Kind::Ethernet, 20);
        let b = adapter("enp4s0", Kind::Ethernet, 21);
        let (window, _) = show("Ethernet", snapshot(vec![a.clone(), b.clone()], None));
        enter(&window, "DNS", "192.0.2.8");
        let has_edit = || nodes(&window).iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("192.0.2.8"));
        update(&window, snapshot(vec![b.clone(), a.clone()], None));
        assert!(has_edit(), "A reordered list moved the edit to another adapter");
        update(&window, snapshot(vec![b], None));
        assert!(!has_edit());
        let mut other = adapter("enp3s0", Kind::Ethernet, 30);
        other.uuid = a.uuid.clone();
        update(&window, snapshot(vec![other], None));
        assert!(!has_edit(), "A new dock inherited an edit by name");
        let mut different_profile = a.clone();
        different_profile.uuid = Some("11111111-1111-1111-1111-111111111111".into());
        update(&window, snapshot(vec![different_profile], None));
        assert!(!has_edit(), "A different connection inherited an edit");
        a.device.path = "/fake/new_path".into();
        update(&window, snapshot(vec![a], None));
        assert!(has_edit());
        check_fields(&window, "Apply", None);
        let reverted = crate::lint::click(&window, "Button", "Revert");
        assert!(!reverted.iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("192.0.2.8")));
        window.close();
    });
}

/// A missing GetSettings reply used to offer a DNS edit against DHCP
/// defaults even when the connection had a manual address and MTU.
#[test]
fn ethernet_waits_for_saved_settings_and_keeps_the_dns_edit_on_retry() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let mut link = adapter("enp3s0", Kind::Ethernet, 20);
        link.v4.method = Some("manual".into());
        link.v4.dhcp = Some(false);
        let saved = nm::Addressing { manual: true, address: "10.64.8.20/23".into(), gateway: "10.64.8.1".into(), dns: Vec::new(), ipv6: nm::Ipv6::LinkLocal, mtu: 1412 };
        let read = |settings| {
            let mut state = snapshot(vec![link.clone()], Some("enp3s0"));
            state.extra.ipv4[0].2 = settings;
            state
        };
        let (tx, actions) = channel();
        static PANEL: OnceLock<Link> = OnceLock::new();
        let panel = PANEL.get_or_init(|| Link { tx, shared: Arc::new(Mutex::new(read(None))) });
        let window = network_window("Ethernet", panel);
        let enabled = |button: &str| nodes(&window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(button) && n.enabled);
        let has = |value: &str| nodes(&window).iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some(value));
        let retry = || {
            assert!(!enabled("Apply") && enabled("Try Again"));
            crate::lint::click(&window, "Button", "Try Again");
            assert!(actions.try_iter().any(|r| matches!(r, Request::Refresh)));
        };
        assert!(!nodes(&window).iter().any(|n| n.role == "TextInput" && matches!(n.name.as_deref(), Some("DNS servers" | "MTU"))), "The panel guessed settings for an unread connection");
        retry();
        update(&window, read(Some(saved.clone())));
        assert!(has("10.64.8.20/23") && has("10.64.8.1") && has("1412"));
        enter(&window, "DNS", "192.0.2.53");
        assert!(enabled("Apply"));

        // The worker publishes a failed read while Apply is still on screen.
        // Even a click on that old frame must not submit an edit.
        let lost = read(None);
        let clicks = olo_kit::lint::drawn(&window, move |cx| {
            let at = cx.agent_nodes().iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.starts_with("Apply"))).unwrap().bounds.center();
            *panel.shared.lock().unwrap() = lost;
            [true, false].map(|down| cx.headless_button(at, olo_kit::MouseButton::Left, down))
        });
        for click in clicks {
            click.recv_timeout(HANG_GUARD).unwrap();
        }
        window.update(|_, cx| cx.invalidate());
        settle(&window);
        assert!(!actions.try_iter().any(|r| matches!(r, Request::Addressing { .. })));
        assert!(has("192.0.2.53") && has("1412"));
        retry();
        update(&window, read(Some(saved.clone())));
        assert!(enabled("Apply") && has("192.0.2.53"));
        crate::lint::click(&window, "Button", "Apply");
        let writes: Vec<_> = actions.try_iter().filter(|r| matches!(r, Request::Addressing { .. })).collect();
        let [Request::Addressing { device, profile, identity: Some(_), owner, before, ipv4 }] = writes.as_slice() else {
            panic!("Expected a single edit of the original Ethernet connection");
        };
        assert_eq!(device, &link.device.path);
        assert_eq!(Some(profile), link.profile.as_ref());
        assert_eq!(owner, ":1.42");
        assert_eq!(**before, saved);
        assert_eq!(*ipv4, nm::Addressing { dns: vec!["192.0.2.53".into()], ..saved.clone() });

        // Another program changed the MTU before a write could succeed.
        // A retry must neither drop the draft nor overwrite that change.
        update(&window, read(None));
        retry();
        update(&window, read(Some(nm::Addressing { mtu: 1440, ..saved })));
        assert!(has("192.0.2.53") && !enabled("Apply") && enabled("Revert"));
        crate::lint::click(&window, "Button", "Revert");
        assert!(has("1440") && !has("192.0.2.53") && !enabled("Apply"));
        window.close();
    });
}

#[test]
fn dns_keeps_the_applied_addresses_beside_their_connections_while_editing() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let mut wired = adapter("enp3s0", Kind::Ethernet, 20);
        let mut wifi = adapter("wlan0", Kind::Wifi, 42);
        wired.device.dns = vec!["192.0.2.1".into()];
        wifi.device.dns = vec!["2001:db8::2".into()];
        let (window, _) = show("DNS", snapshot(vec![wired.clone(), wifi.clone()], Some("wlan0")));
        enter(&window, "DNS servers", "192.0.2.44");
        window.with(|cx| {
            olo_kit::words::set("fr");
            cx.refresh();
        });
        update(&window, snapshot(vec![wifi.clone()], Some("wlan0")));
        assert!(!names(&window, "Label").iter().any(|s| s == "enp3s0:"));
        update(&window, snapshot(vec![wifi.clone(), wired], Some("wlan0")));
        let labels = names(&window, "Label");
        for row in [["enp3s0:", "192.0.2.1"], ["wlan0:", "2001:db8::2"]] {
            assert!(labels.windows(2).any(|pair| pair == row), "{labels:?}");
        }
        assert!(nodes(&window).iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("192.0.2.44")));
        assert!(!labels.iter().any(|s| s == "192.0.2.44"));
        let mut down = snapshot(vec![wifi], Some("wlan0"));
        down.extra.conf.dns.servers = vec!["192.0.2.44".into()];
        update(&window, down);
        assert!(names(&window, "Label").windows(2).any(|pair| pair == ["wlan0:", "192.0.2.44"]));
        window.close();
    });
}

#[test]
fn details_show_the_live_wifi_address_and_each_familys_route() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let mut wifi = adapter("wlan0", Kind::Wifi, 42);
        wifi.current_mac = Some("02:00:00:02:00:23".into());
        wifi.v4.expiry = Some(1_800_000_000);
        wifi.v6 = Family { addresses: vec!["2001:db8::42/64".into()], method: Some("auto".into()), default: Some(false), connectivity: Some(3), route_metric: Some(123), ..Family::default() };
        let (window, _) = show("Details", snapshot(vec![wifi.clone()], Some("wlan0")));
        let labels = names(&window, "Label");
        let has = |key: &str, value: &str| labels.windows(2).any(|v| v[0] == key && v[1] == value);
        assert!(has("Current MAC address:", wifi.current_mac.as_ref().unwrap()), "{labels:?}");
        assert!(has("Permanent MAC address:", &wifi.device.hw_address));
        assert!(has("Address assignment:", "Using DHCP") && has("Address assignment:", "Automatically"));
        assert!(has("Lease expires:", &olo_kit::when::full(1_800_000_000, olo_protocol::Settings::default().clock.twenty_four_hour)));
        assert!(has("Default route:", "Yes") && has("Default route:", "No"));
        assert!(has("Route priority:", "600") && !has("Route priority:", "123"));
        assert!(has("Internet access:", "Full") && has("Internet access:", "Limited"));
        assert!(has("IP address:", "2001:db8::42/64"));
        // The last successful IPv4 check outlives its route. IPv6 still
        // works, even on the same adapter and with the same check result.
        wifi.v4.default = Some(false);
        wifi.v4.gateway = None;
        wifi.device.gateway = None;
        wifi.v6.default = Some(true);
        wifi.v6.gateway = Some("fe80::1".into());
        wifi.v6.connectivity = Some(4);
        wifi.current_mac = wifi.permanent_mac.clone();
        update(&window, snapshot(vec![wifi], Some("wlan0")));
        let labels = names(&window, "Label");
        assert!(!labels.iter().any(|s| s == "Permanent MAC address:"));
        let access: Vec<_> = labels.windows(2).filter(|v| v[0] == "Internet access:").map(|v| v[1].as_str()).collect();
        assert_eq!(access, ["Last check passed", "Full"]);
        window.close();
    });
}

#[test]
fn wifi_join_and_disconnect_follow_the_access_point_when_another_radio_appears_first() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let home = adapter("wlan0", Kind::Wifi, 42);
        let (window, requests) = show("Wi-Fi", snapshot(vec![home.clone()], Some("wlan0")));
        crate::lint::click(&window, "Row", "Olo Guest");

        // Both networks still belong to wlan0 after the USB radio appears.
        let mut usb = adapter("wlan1", Kind::Wifi, 43);
        usb.device.connection = None;
        usb.device.state = 30;
        usb.active = None;
        let mut refreshed = snapshot(vec![usb, home], Some("wlan0"));
        refreshed.status.as_mut().unwrap().as_mut().unwrap().networks[1].active = true;
        update(&window, refreshed);
        assert!(names(&window, "Label").iter().any(|s| s.contains("Olo Home")));

        crate::lint::click(&window, "Button", "Join");
        assert!(requests.try_iter().any(|r| matches!(r, Request::Join(device, net, None) if device == "/fake/wlan0" && net.ssid == "Olo Guest")));
        crate::lint::click(&window, "Row", "Olo Home");
        crate::lint::click(&window, "Button", "Disconnect");
        assert!(requests.try_iter().any(|r| matches!(r, Request::Disconnect(device) if device == "/fake/wlan0")));
        window.close();
    });
}

#[test]
fn wifi_offers_sign_in_instead_of_describing_a_portal_as_a_fallback() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let here = || {
            let mut state = snapshot(vec![adapter("enp3s0", Kind::Ethernet, 20), adapter("wlan0", Kind::Wifi, 42)], Some("enp3s0"));
            let wifi = state.status.as_mut().unwrap().as_mut().unwrap();
            wifi.networks[1].active = true;
            wifi.networks[1].known = true;
            state
        };
        let (window, _) = show("Wi-Fi", here());
        let fallback = || names(&window, "Label").iter().any(|line| line.contains("Available as a fallback"));
        assert!(fallback());
        assert!(!names(&window, "Button").iter().any(|b| b == "Open Doctor…"));
        let mut portal = here();
        let status = portal.status.as_mut().unwrap().as_mut().unwrap();
        status.portal = Some(nm::Portal { network: "Olo Home".into(), device: "/fake/wlan0".into(), url: "https://sign-in.example.test/".into(), named: true });
        update(&window, portal);
        assert!(!fallback());
        assert!(names(&window, "Button").iter().any(|b| b == "Open Sign-In Page"));
        assert!(names(&window, "Label").iter().any(|line| line.contains("sign-in needed")));
        update(&window, here());
        assert!(fallback());
        assert!(!names(&window, "Button").iter().any(|b| b == "Open Sign-In Page"));
        window.close();
    });
}

#[test]
fn empty_dhcp_fields_never_present_manual_examples_as_addresses() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
        let _lint = Lint::new();
        let mut wired = adapter("enp3s0", Kind::Ethernet, 20);
        wired.device.gateway = None;
        wired.v4.gateway = None;
        let here = |d: &ObservedDevice, manual| {
            let mut state = snapshot(vec![d.clone()], Some("enp3s0"));
            state.extra.ipv4[0].2.as_mut().unwrap().manual = manual;
            state
        };
        let (window, _) = show("Ethernet", here(&wired, false));
        // The accessible field value is empty in both modes. Check the hint
        // actually drawn beside the missing lease or router.
        let examples = || {
            let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
            ["192.168.1.20/24", "192.168.1.1"].map(|example| lines.iter().any(|(line, ..)| line == example))
        };
        assert_eq!(examples(), [false, false], "A lease with no router displayed an example gateway");
        wired.device.addresses.clear();
        wired.v4.addresses.clear();
        update(&window, here(&wired, false));
        assert_eq!(examples(), [false, false], "A missing lease displayed an example IP address");
        update(&window, here(&wired, true));
        assert_eq!(examples(), [true, true], "Manual entry lost the examples");
        update(&window, here(&wired, false));
        assert_eq!(examples(), [false, false]);
        window.with(|cx| {
            olo_kit::words::set("de");
            cx.refresh();
        });
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
        for hint in ["Aus dem Netzwerk", "Automatisch"] {
            assert!(lines.iter().any(|(text, ..)| text == hint), "{hint}: {lines:?}");
        }
        assert!(!lines.iter().any(|(text, ..)| matches!(text.as_str(), "From the network" | "Automatic")));
        window.close();
    });
}

#[test]
fn service_order_recovers_from_a_missed_read_without_another_notification() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "unix:path=/nonexistent/olo-test-bus"), ("OLO_FAKE_NETWORKS", "1")], || {
        let _lint = Lint::new();
        let (tx, controls) = channel();
        static DISPLAY: OnceLock<Link> = OnceLock::new();
        let link = DISPLAY.get_or_init(|| Link { tx, shared: Arc::default() });
        let window = network_window("Service Order", link);
        let (requests, rx) = channel();
        let (paint, changes) = channel();
        let driver = std::thread::spawn(move || {
            // One timeout during opening, another as Wi-Fi takes over. No
            // further signal arrives to rescue either read.
            let mut replies = [None, Some("enp3s0"), None, Some("wlan0")].into_iter();
            let read = || {
                let Some(primary) = replies.next().expect("unexpected extra status read") else {
                    return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
                };
                let status = snapshot(vec![adapter("enp3s0", Kind::Ethernet, 20), adapter("wlan0", Kind::Wifi, 42)], Some(primary));
                Ok((status.status.unwrap().unwrap(), status.extra))
            };
            work(
                rx,
                &AtomicBool::new(false),
                &link.shared,
                || {
                    let _ = paint.send(());
                },
                |_, _| panic!("Service Order should not scan for Wi-Fi networks"),
                read,
            );
        });
        let refresh = |request| {
            requests.send(request).unwrap();
            changes.recv_timeout(HANG_GUARD).expect("the panel never received its new primary");
            window.update(|_, cx| cx.invalidate());
            settle(&window);
            names(&window, "Row")
        };
        // Signal registration happened before the panel came on screen.
        requests.send(Request::Refresh).unwrap();
        let rows = refresh(controls.recv_timeout(HANG_GUARD).expect("the window did not request status"));
        assert!(rows.first().is_some_and(|r| r.contains("Ethernet") && r.contains("In use")), "opening: {rows:?}");
        crate::lint::click(&window, "Row", "In use");
        crate::lint::click(&window, "Button", "Move Down");
        let rows = refresh(Request::Refresh);
        assert!(rows.first().is_some_and(|r| r.contains("Wi-Fi") && r.contains("In use")), "handoff: {rows:?}");
        check_fields(&window, "Apply", None);
        window.close();
        drop(requests);
        driver.join().unwrap();
    });
}

#[test]
fn rescan_waits_for_fresh_results_and_keeps_the_selected_network() {
    crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "unix:path=/nonexistent/olo-test-bus"), ("OLO_FAKE_NETWORKS", "1")], || {
        let _lint = Lint::new();
        let (tx, actions) = channel();
        static LINK: OnceLock<Link> = OnceLock::new();
        let link = LINK.get_or_init(|| Link { tx, shared: Arc::default() });
        let window = network_window("Wi-Fi", link);
        let (requests, rx) = channel();
        let (paint, changes) = channel();
        let (send, results) = channel();
        let (called, scans) = channel();
        let driver = std::thread::spawn(move || {
            let mut count = 0;
            work(
                rx,
                &AtomicBool::new(false),
                &link.shared,
                || paint.send(()).unwrap(),
                |owner, path| {
                    assert_eq!(owner, ":1.42");
                    count += 1;
                    called.send(path.to_owned()).unwrap();
                    if count == 3 { Err(olo_system::Error::Failure("scan refused".into())) } else { Ok(()) }
                },
                || Ok(results.recv_timeout(HANG_GUARD).expect("unexpected network read")),
            );
        });
        let paint = || {
            changes.recv_timeout(HANG_GUARD).expect("the Wi-Fi page did not refresh");
            window.update(|_, cx| cx.invalidate());
            settle(&window);
        };
        let publish = |stamp, enabled| {
            let mut wifi = adapter("wlan0", Kind::Wifi, 42);
            wifi.last_scan = stamp;
            let state = snapshot(vec![wifi], None);
            let mut status = state.status.unwrap().unwrap();
            status.wireless_hardware = enabled;
            if stamp >= Some(3) {
                status.networks.reverse();
                status.networks.rotate_left(1);
                status.networks[1].ssid = "East".into();
            }
            send.send((status, state.extra)).unwrap();
            requests.send(Request::Refresh).unwrap();
            paint();
        };
        let queue_click = || {
            // Read the first frame after the click while the worker still
            // has no way to see the request or supply a status update.
            let shown = crate::lint::click(&window, "Button", "Rescan");
            assert!(shown.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Scanning…") && !n.enabled), "feedback must not wait for the worker");
            actions.recv_timeout(HANG_GUARD).expect("Rescan did not send a request")
        };
        let enabled = |label: &str| nodes(&window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(label) && n.enabled);
        requests.send(actions.recv_timeout(HANG_GUARD).unwrap()).unwrap();
        publish(Some(1), false);
        assert!(!enabled("Rescan"));
        assert!(names(&window, "Row").is_empty());
        assert!(!names(&window, "Button").iter().any(|s| s == "Start"));
        publish(Some(1), true);
        assert_eq!(scans.recv_timeout(HANG_GUARD).unwrap(), "/fake/wlan0");
        // The first click can use the scan already in flight on opening.
        let queued = queue_click();
        for reading in [None, Some(-1), Some(0)] {
            publish(reading, true);
            assert!(!enabled("Rescan"));
        }
        publish(Some(2), true);
        // The completion was already queued ahead of the click. A second
        // scan now would be redundant and could hit the service's rate limit.
        requests.send(queued).unwrap();
        publish(Some(2), false);
        publish(Some(2), true);
        assert!(enabled("Rescan") && scans.try_recv().is_err());
        crate::lint::click(&window, "Row", "Olo Home");
        crate::lint::click(&window, "PasswordInput", "Password");
        olo_kit::lint::drawn(&window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("test password".into())));
        settle(&window);
        assert!(enabled("Join"));
        requests.send(queue_click()).unwrap();
        assert_eq!(scans.recv_timeout(HANG_GUARD).unwrap(), "/fake/wlan0");
        publish(Some(3), true);
        assert!(enabled("Join") && enabled("Rescan"));
        assert!(names(&window, "Row").iter().any(|s| s.contains("East")));
        // Failure keeps the last good results and makes retry available.
        requests.send(queue_click()).unwrap();
        paint();
        assert!(enabled("Rescan") && enabled("Join"));
        assert!(names(&window, "Label").iter().any(|line| line.contains("Couldn’t refresh")));
        window.close();
        drop(requests);
        driver.join().unwrap();
    });
}

#[test]
fn ethernet_shows_traffic_during_a_wifi_scan_and_keeps_edits_when_it_finishes() {
    let mut scratch = None;
    if own_program_with(std::thread::current().name().unwrap(), |child| {
        let root = scratch.insert(test_dir::new("olo-network-")).path();
        let stats = root.join("sys/class/net/enp3s0/statistics");
        std::fs::create_dir_all(&stats).unwrap();
        std::fs::write(stats.join("rx_bytes"), "8192").unwrap();
        std::fs::write(stats.join("tx_bytes"), "4096").unwrap();
        child.env("OLO_NET_ROOT", root).env("OLO_NM_BUS", "unix:path=/nonexistent/olo-test-bus").env("OLO_FAKE_NETWORKS", "1").env("OLO_LANGUAGE", "en");
    })
    .is_some()
    {
        return;
    }
    let _lint = Lint::new();
    let (tx, actions) = channel();
    static LINK: OnceLock<Link> = OnceLock::new();
    let link = LINK.get_or_init(|| Link { tx, shared: Arc::default() });
    let window = network_window("Wi-Fi", link);
    let (requests, rx) = channel();
    let (paint, changes) = channel();
    let (started, scanning) = channel();
    let (send, results) = channel();
    let driver = std::thread::spawn(move || {
        work(
            rx,
            &AtomicBool::new(false),
            &link.shared,
            || paint.send(()).unwrap(),
            |_, _| {
                started.send(()).unwrap();
                Ok(())
            },
            || Ok(results.try_recv().expect("reading Ethernet counters must not request another network snapshot")),
        );
    });
    let forward = || requests.send(actions.recv_timeout(HANG_GUARD).unwrap()).unwrap();
    let redraw = || {
        changes.recv_timeout(HANG_GUARD).expect("the network page did not refresh");
        window.update(|_, cx| cx.invalidate());
        settle(&window);
    };
    let publish = |stamp| {
        let mut wifi = adapter("wlan0", Kind::Wifi, 42);
        wifi.last_scan = Some(stamp);
        let state = snapshot(vec![wifi, adapter("enp3s0", Kind::Ethernet, 20)], Some("enp3s0"));
        send.send((state.status.unwrap().unwrap(), state.extra)).unwrap();
        requests.send(Request::Refresh).unwrap();
        redraw();
    };

    forward();
    publish(1);
    scanning.recv_timeout(HANG_GUARD).unwrap();
    crate::lint::click(&window, "Button", "Rescan");
    forward();
    crate::lint::click(&window, "Tab", "Ethernet");
    forward();
    // No new snapshot until the panel has shown both counters.
    redraw();
    let traffic = olo_kit::tr!("{} received, {} sent", olo_kit::files::format_size(8192), olo_kit::files::format_size(4096));
    assert!(names(&window, "Label").contains(&traffic));
    enter(&window, "DNS", "192.0.2.8");
    publish(2);
    assert!(nodes(&window).iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("192.0.2.8")));
    check_fields(&window, "Apply", None);
    window.close();
    drop(requests);
    driver.join().unwrap();
}

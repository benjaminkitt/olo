//! Deskbar shows a finding on its link and opens Doctor for that finding.
//! The Ethernet route worker checks whether it can repair a missing route.

use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    os::unix::fs::OpenOptionsExt as _,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
};

use olo_kit::{
    Menu,
    notify::{Note, NoteEvent, NoteId, NoteKind, Notifier},
    words::tr,
};
use olo_system::network::{
    Kind, Links,
    health::{self, Action, Adapter, Confidence, Issue},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    id: String,
    incident: String,
    issue: Issue,
    action: Option<Action>,
    adapter: Option<(Adapter, String)>,
    /// None if this exact device has no tray icon. Another dock
    /// must keep its own status, even if both use Ethernet.
    pub slot: Option<Kind>,
}

impl Warning {
    pub fn label(&self) -> &'static str {
        match self.issue {
            Issue::SelfConflict | Issue::Duplicate | Issue::Conflict => tr("Address conflict"),
            Issue::NoAddress => tr("No IP address"),
            Issue::MissingRoute => tr("No default route"),
            Issue::Dns => tr("DNS problem"),
            Issue::RepeatedLoss => tr("Repeated connection loss"),
            Issue::Limited => tr("Limited connectivity"),
            Issue::ManagerUnavailable => tr("NetworkManager is unavailable"),
        }
    }

    pub fn title(&self) -> String {
        let Some((kind, interface)) = &self.adapter else { return self.label().to_owned() };
        let service = match kind {
            Adapter::Wifi => tr("Wi-Fi"),
            Adapter::Ethernet => tr("Ethernet"),
        };
        let name = if interface.is_empty() { service.to_owned() } else { olo_kit::tr!("{} ({})", service, olo_kit::style::one_line(interface)) };
        olo_kit::tr!("{}: {}", name, self.label())
    }

    fn note(&self, action: Action) -> Note {
        let body = match action {
            Action::LimitArp => tr("Another adapter on this computer answered for this IP address."),
            Action::Renew if self.issue == Issue::Duplicate => tr("Another device is using this IP address."),
            Action::Renew if self.issue == Issue::MissingRoute => tr("The adapter received an IP address but no default route."),
            Action::Renew => tr("Doctor can reconnect this adapter to request a new address."),
            Action::StartManager => tr("Doctor can help you start NetworkManager."),
        };
        let args = ["--network", self.id.as_str()];
        Note::new(self.title()).body(body).icon("doctor").kind(NoteKind::Important).action("default", tr("Open Doctor…")).action("open", tr("Open Doctor…")).shows(args).runs("open", args)
    }
}

pub type Warnings = Arc<[Warning]>;

/// The signal watcher and the Ignore file watcher both publish through
/// this object. Changes to the Wi-Fi rate need no file or bus work.
#[derive(Default)]
pub struct Watch {
    last: Vec<Warning>,
    shown: Warnings,
    wake: Option<mpsc::SyncSender<()>>,
}

impl Watch {
    pub fn read(&mut self, links: &Links, recheck: bool, ignored: impl Fn(&str) -> bool) -> Warnings {
        let mut now = Vec::new();
        for p in &links.health.problems {
            if !p.current || p.confidence != Confidence::Confirmed || !health::valid_id(&p.id) {
                continue;
            }
            let mut slot = None;
            if let Some(d) = &p.local {
                if links.portal.as_ref().is_some_and(|portal| portal.device == d.path) {
                    continue;
                }
                slot = match d.adapter {
                    Adapter::Ethernet if links.wired.as_ref().is_some_and(|w| w.path == d.path) => Some(Kind::Ethernet),
                    Adapter::Wifi if links.wifi.is_some() && links.wifi_device.as_ref().is_some_and(|w| w.path == d.path) => Some(Kind::Wifi),
                    _ => None,
                };
            }
            now.push(Warning { id: p.id.clone(), incident: p.incident.clone(), issue: p.issue, action: p.action, adapter: p.local.as_ref().map(|d| (d.adapter, d.interface.clone())), slot });
        }
        if recheck || now != self.last {
            self.last = now;
            self.shown = self.last.iter().filter(|w| !ignored(&w.id)).cloned().collect();
        }
        self.shown.clone()
    }

    /// A single worker for the desktop, even with several displays. A
    /// burst or a late notification service only needs the latest state.
    pub fn announce(&mut self) {
        if let Some(wake) = &self.wake {
            match wake.try_send(()) {
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => return,
                Err(mpsc::TrySendError::Disconnected(_)) => self.wake = None,
            }
        }
        if !self.shown.iter().any(|w| w.action.is_some()) || std::env::var_os("OLO_SCREEN").is_some_and(|name| !name.is_empty()) {
            return;
        }
        let (wake, events) = mpsc::sync_channel(1);
        let _ = wake.try_send(());
        if let Err(e) = std::thread::Builder::new().name("deskbar-network".into()).spawn(move || announcements(events)) {
            tracing::warn!("couldn't start network notifications: {e}");
            return;
        }
        self.wake = Some(wake);
    }
}

pub fn menu(mut m: Menu, warnings: &[Warning], slot: Option<Kind>) -> Menu {
    for w in warnings.iter().filter(|w| w.slot == slot) {
        let description = if slot.is_some() { w.label().to_owned() } else { w.title() };
        m = m.note(description).item("Open Doctor…", format!("network-doctor:{}", w.id));
    }
    m
}

pub fn open(id: &str) {
    if !health::valid_id(id) {
        return;
    }
    let id = id.to_owned();
    olo_kit::app_kit::pool::run(move || {
        let program = olo_xdg::find_program("olo-doctor").unwrap_or_else(|| "olo-doctor".into());
        if let Err(e) = olo_xdg::open::spawn(&[program.into_os_string(), "--network".into(), id.into()]) {
            tracing::warn!("couldn't open the network finding in Olo Doctor: {e}");
        }
    })
    .detach();
}

const KEEP: usize = 64;

/// Remember only opaque episode IDs across shell restarts. A lost
/// observation, a new primary or a dismissal never rearms an episode.
struct Recent {
    path: PathBuf,
    ids: VecDeque<String>,
}

impl Recent {
    fn load(path: PathBuf) -> Self {
        let mut ids: VecDeque<String> = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&path)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))
            .and_then(|f| serde_json::from_reader(f.take(4096)).ok())
            .unwrap_or_default();
        ids.retain(|id| health::valid_id(id));
        ids.truncate(KEEP);
        Self { path, ids }
    }

    fn post(&mut self, warnings: &[Warning], mut send: impl FnMut(&Warning, Note)) {
        for w in warnings {
            let Some(action) = w.action else { continue };
            if !health::valid_id(&w.incident) || self.ids.contains(&w.incident) {
                continue;
            }
            self.ids.push_front(w.incident.clone());
            self.ids.truncate(KEEP);
            if let Err(e) = olo_kit::store::write_private(&self.path, &serde_json::to_vec(&self.ids).unwrap()) {
                tracing::warn!("couldn't remember network notices for this session: {e}");
            }
            send(w, w.note(action));
        }
    }
}

fn announcements(events: mpsc::Receiver<()>) {
    if !olo_kit::notify::service_comes() {
        return;
    }
    let mut recent = Recent::load(olo_xdg::state_runtime_dir().join("deskbar-network-notices.json"));
    let live = Arc::new(Mutex::new(HashMap::<NoteId, (String, String)>::new()));
    let targets = live.clone();
    let notes = Notifier::with_events("Network", "olo-doctor", move |event| {
        let mut targets = targets.lock().unwrap();
        match event {
            NoteEvent::Action { id, key, .. } if key == "default" || key == "open" => {
                if let Some((target, _)) = targets.get(&id) {
                    open(target);
                }
            }
            NoteEvent::Closed { id } => {
                targets.remove(&id);
            }
            _ => {}
        }
    });
    while events.recv().is_ok() {
        let current = super::status::warnings();
        let mut live = live.lock().unwrap();
        live.retain(|note, (id, incident)| {
            let keep = current.iter().any(|w| &w.id == id && &w.incident == incident && w.action.is_some());
            if !keep {
                notes.close(*note);
            }
            keep
        });
        recent.post(&current, |w, note| {
            let id = notes.new_id();
            live.insert(id, (w.id.clone(), w.incident.clone()));
            notes.show(Some(id), note);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_system::network::{
        Device, Portal, Wifi,
        health::{Endpoint, Health, Problem},
    };

    const FINDING: &str = "network-111111111111111111111111";
    const INCIDENT: &str = "network-222222222222222222222222";

    fn dock() -> Links {
        let device = |kind, name: &str| Device {
            kind,
            path: format!("/sample/{name}"),
            interface: name.into(),
            state: 100,
            reason: 0,
            hw_address: String::new(),
            connection: Some("Studio".into()),
            addresses: vec![if kind == Kind::Ethernet { "192.0.2.7/24" } else { "192.0.2.9/24" }.into()],
            gateway: (kind == Kind::Wifi).then(|| "192.0.2.1".into()),
            dns: Vec::new(),
            speed: Some(1000),
        };
        let wired = device(Kind::Ethernet, "dock1");
        let problem = Problem {
            id: FINDING.into(),
            incident: INCIDENT.into(),
            issue: Issue::MissingRoute,
            confidence: Confidence::Confirmed,
            current: true,
            local: Some(Endpoint {
                adapter: Adapter::Ethernet,
                interface: wired.interface.clone(),
                ifindex: 7,
                path: wired.path.clone(),
                current_mac: None,
                permanent_mac: None,
                addresses: wired.addresses.clone(),
                gateway: None,
                metric: None,
                arp_ignore: None,
                arp_announce: None,
            }),
            peer: None,
            address: Some([192, 0, 2, 7].into()),
            conflict_mac: None,
            times_ms: Vec::new(),
            dhcp: true,
            action: Some(Action::Renew),
        };
        Links {
            primary: Some(Kind::Wifi),
            wired: Some(wired),
            wifi: Some(Wifi { ssid: Some("Studio".into()), strength: 87 }),
            wifi_device: Some(device(Kind::Wifi, "wlan1")),
            health: Arc::new(Health { available: true, problems: vec![problem], ..Default::default() }),
            ..Default::default()
        }
    }

    #[test]
    fn the_failed_link_opens_its_exact_doctor_finding_without_taking_over_the_portal() {
        let mut links = dock();
        links.portal = Some(Portal { network: "Studio".into(), device: "/sample/wlan1".into(), url: "https://sign-in.example.test/".into(), named: true });
        let warnings = Watch::default().read(&links, false, |_| false);
        let menu = |kind| crate::link_menu(kind, &links, &warnings, |_| None);
        let cmd = format!("network-doctor:{FINDING}");
        let wired = menu(Kind::Ethernet);
        assert!(wired.find_action(&cmd).is_some_and(|a| a.enabled), "the failed dock has no link to its Doctor finding");
        assert!(wired.find_action("pref:network/Ethernet").is_some());
        assert!(wired.find_action("portal:open").is_none());
        let wifi = menu(Kind::Wifi);
        assert!(wifi.find_action("portal:open").is_some_and(|a| a.enabled));
        assert!(wifi.find_action(&cmd).is_none());

        // The failed dock is still present, but another Ethernet link is
        // now the one in the tray. Give the problem its own menu.
        links.wired.as_mut().unwrap().path = "/sample/dock2".into();
        let warnings = Watch::default().read(&links, false, |_| false);
        assert!(crate::link_menu(Kind::Ethernet, &links, &warnings, |_| None).find_action(&cmd).is_none());
        assert!(super::menu(Menu::new("Network"), &warnings, None).find_action(&cmd).is_some());
    }

    #[test]
    fn standing_by_requires_a_usable_fallback_route() {
        use olo_system::{
            netconf::Service,
            network::observed::{Family, ObservedDevice},
        };
        crate::test_language::in_language("en", || {
            let mut links = dock();
            let mut wired = links.wired.clone().unwrap();
            wired.gateway = Some("192.0.2.1".into());
            links.wired = Some(wired.clone());
            let wifi = links.wifi_device.clone().unwrap();
            let connected = |device| ObservedDevice {
                device,
                active: None,
                profile: None,
                uuid: None,
                current_mac: None,
                permanent_mac: None,
                udi: None,
                driver: None,
                physical: Some(true),
                managed: Some(true),
                flags: None,
                v4: Family { default: Some(true), connectivity: Some(4), never_default: Some(false), policy_routing: Some(false), ..Default::default() },
                v6: Family::default(),
                complex: false,
                ssid: None,
                ap: None,
                strength: None,
                last_scan: None,
            };
            links.health = Arc::new(Health {
                primary: Some(wifi.path.clone()),
                order: vec![Service::Wifi, Service::Ethernet],
                devices: vec![connected(wired), connected(wifi)],
                available: true,
                ..Default::default()
            });
            let says = |links: &Links, kind, label: &str| {
                let m = crate::link_menu(kind, links, &[], |_| None);
                m.items.iter().any(|item| matches!(item, olo_kit::MenuItem::Action(a) if a.label.starts_with(label)))
            };
            let standby = |links: &Links| says(links, Kind::Ethernet, "Standing By");
            let in_use = |links: &Links, kind| says(links, kind, "In Use for Internet Traffic");
            assert!(in_use(&links, Kind::Wifi), "the working default has no separate gateway");
            assert!(standby(&links));

            // A different adapter of the same kind cannot inherit the primary's route.
            let mut other = links.clone();
            let second = other.wifi_device.as_mut().unwrap();
            second.path = "/sample/wlan2".into();
            Arc::make_mut(&mut other.health).devices.push(connected(second.clone()));
            assert!(!in_use(&other, Kind::Wifi) && !standby(&other));

            // A stale primary can keep its name and gateway after losing its default.
            let mut stale = links.clone();
            stale.primary = Some(Kind::Ethernet);
            let view = Arc::make_mut(&mut stale.health);
            view.primary = Some(view.devices[0].device.path.clone());
            view.order.reverse();
            view.devices[0].v4.default = Some(false);
            view.devices[0].v4.gateway = Some("192.0.2.1".into());
            assert!(!in_use(&stale, Kind::Ethernet));
            assert!(!says(&stale, Kind::Wifi, "Standing By"));

            // An IPv4 gateway cannot verify an unchecked IPv6 route.
            Arc::make_mut(&mut stale.health).devices[0].v6.default = Some(true);
            assert!(!in_use(&stale, Kind::Ethernet));
            // A working IPv6 route restores Ethernet, but Wi-Fi still carries IPv4.
            Arc::make_mut(&mut stale.health).devices[0].v6.gateway = Some("fe80::1".into());
            assert!(in_use(&stale, Kind::Ethernet));
            assert!(!says(&stale, Kind::Wifi, "Standing By"));

            Arc::make_mut(&mut links.health).complex = true;
            assert!(!standby(&links), "a VPN can route traffic through both links");
            let view = Arc::make_mut(&mut links.health);
            view.complex = false;
            view.devices[0].v4.never_default = Some(true);
            view.devices[0].v4.default = Some(false);
            assert!(!standby(&links), "the second link serves a local network");
        });
    }

    #[test]
    fn a_network_incident_is_announced_once_across_fallback_and_shell_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recent.json");
        let mut recent = Recent::load(path.clone());
        let mut watch = Watch::default();
        let mut links = dock();
        links.primary = None;
        let mut sent = Vec::new();
        let mut report = |recent: &mut Recent, links: &Links, ignored| {
            let shown = watch.read(links, true, |id| ignored && id == FINDING);
            recent.post(&shown, |_, note| sent.push(note));
            shown
        };
        assert!(report(&mut recent, &links, true).is_empty());
        fn problem(l: &mut Links) -> &mut Problem {
            &mut Arc::make_mut(&mut l.health).problems[0]
        }
        problem(&mut links).confidence = Confidence::Uncertain;
        assert!(report(&mut recent, &links, false).is_empty());
        problem(&mut links).confidence = Confidence::Confirmed;
        problem(&mut links).action = None;
        problem(&mut links).issue = Issue::Duplicate;
        problem(&mut links).dhcp = false;
        let visible = report(&mut recent, &links, false);
        assert!(menu(Menu::new("Network"), &visible, Some(Kind::Ethernet)).find_action(&format!("network-doctor:{FINDING}")).is_some());
        assert!(!path.exists());
        links = dock();
        links.primary = None;
        report(&mut recent, &links, false);
        links.primary = Some(Kind::Wifi);
        report(&mut recent, &links, false);
        assert!(report(&mut recent, &Links::default(), false).is_empty());
        let mut restarted = Recent::load(path);
        report(&mut restarted, &links, false);
        problem(&mut links).current = false;
        assert!(report(&mut restarted, &links, false).is_empty());
        problem(&mut links).current = true;
        problem(&mut links).incident = "network-333333333333333333333333".into();
        report(&mut restarted, &links, false);
        assert_eq!(sent.len(), 2);
        for note in sent {
            assert_eq!(note.kind, NoteKind::Important);
            assert_eq!(note.shows, ["--network", FINDING]);
            assert_eq!(note.runs, [("open".to_owned(), note.shows)]);
        }
    }
}

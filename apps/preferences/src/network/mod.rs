//! Network: Wi-Fi networks in range (join, leave, forget), wired links
//! (connect, DHCP or their own addresses), the services' order, DNS of
//! one's own, /etc/hosts, traffic shaping, and each interface's
//! addresses. Talks to NetworkManager natively (`olo_system::network`)
//! on a worker thread that reads its state every two seconds, scans now
//! and then, and makes the changes, so the window never waits on it;
//! what needs root goes through `olo-net-admin` (`admin.rs`), started
//! through polkit once.

mod admin;
mod dns;
mod ethernet;
mod hosts_tab;
mod order;
mod shaping_tab;
mod vpn;

use olo_sync::Mutex;
use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        mpsc::{RecvTimeoutError, Sender, channel},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    Bounds, Child, ClickEvent, Cx, Element, Hsla, IntoElement, Painter, ParentElement as _, PathBuilder, Pixels, SharedString, Styled as _, View, WindowCx, WindowOptions, div,
    file_panel::{self, FilePanel, PanelResult},
    metrics as m, point, px, size, style,
    widgets::{Button, CheckBox, Column, ColumnListView, EmptyState, LinkButton, ListModel, MenuField, StringView, TextControl, TextField, TextFieldEvent, separator},
    words::tr,
};
use olo_system::{
    hosts::{Host, HostsFile},
    netconf::NetConf,
    network::{
        self as nm, Device, Enterprise, Kind, Network, Status,
        repair::{self, Candidate, Outcome},
    },
    shaping::{self, Shaping},
};

use crate::{Msg, PanelView, form::Ui, panel};

enum Request {
    Wireless(bool),
    Join(String, Network, Option<String>),
    JoinEnterprise(String, Network, Box<nm::Enterprise>),
    Disconnect(String),
    Forget(String),
    /// A wired link connected (its saved connection, or a new one).
    Connect(String),
    /// NetworkManager reported a lease, route or activation change.
    Routes,
    /// The exact connection the person saw when they asked for a repair.
    Repair(Box<Candidate>),
    /// A connection's IPv4 settings, and its link given them.
    Addressing {
        device: String,
        profile: String,
        ipv4: nm::Addressing,
    },
    /// The services' order and DNS of one's own (root).
    Conf(NetConf),
    /// /etc/hosts as `text`, if it's still `was` (root).
    Hosts {
        text: String,
        was: String,
    },
    /// A link shaped, or not (root).
    Shape {
        interface: String,
        shaping: Shaping,
    },
    /// The panel closed: the root helper let go.
    EndAdmin,
    /// A VPN brought up (its saved connection).
    VpnUp(String),
    /// An active connection taken down (a VPN, the hotspot).
    Deactivate(String),
    /// A saved connection deleted (a VPN).
    Delete(String),
    /// A WireGuard configuration file saved as a VPN.
    ImportWireguard(PathBuf),
    /// The Wi-Fi adapter made a hotspot.
    StartHotspot {
        device: String,
        ssid: String,
        password: String,
    },
}

/// What the tabs past Wi-Fi show. Settings follow link changes. The
/// Ethernet page also follows traffic while it is visible.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Extra {
    /// Olo's conf.d file: the order and DNS of one's own.
    pub conf: NetConf,
    /// /etc/hosts: its entries and its text as read (Err: unreadable).
    pub hosts: Option<Result<(Vec<Host>, String), String>>,
    /// Each link's shaping (its interface).
    pub shaping: Vec<(String, Shaping)>,
    /// Capture counters on the network worker, never while drawing the panel.
    traffic: Vec<(String, (u64, u64))>,
    /// Each wired link's connection (its path, its saved connection) and
    /// that one's IPv4 settings.
    pub ipv4: Vec<(String, Option<String>, nm::Addressing)>,
    /// The VPNs saved, and whether each is up.
    pub vpns: Vec<nm::Vpn>,
    /// The hotspot this computer makes, if it's on.
    pub hotspot: Option<nm::Hotspot>,
    /// None if the worker could not check the lease against the active routes.
    repairs: Option<Vec<Candidate>>,
    last_repair: Option<(Candidate, RepairNotice)>,
}

#[derive(Clone, Copy, PartialEq)]
enum RepairNotice {
    Submitted,
    Blocked,
    Failed,
}

impl Extra {
    fn candidate(&self, d: &Device) -> Option<&Candidate> {
        self.repairs.as_ref()?.iter().find(|c| d.connected() && d.gateway.is_none() && c.device == d.path && c.interface == d.interface)
    }
}

/// NetworkManager can still name a link as primary after its routes
/// disappear. Require a gateway on that exact adapter in either family.
fn primary(status: &Status) -> Option<Kind> {
    let path = status.primary_device.as_deref()?;
    let d = status.devices.iter().find(|d| d.connected() && d.path == path && Some(d.kind) == status.primary)?;
    (status.primary_ipv6 || d.gateway.is_some()).then_some(d.kind)
}

fn read_repairs(status: &Status) -> Option<Vec<Candidate>> {
    if !status.devices.iter().any(|d| d.kind == Kind::Ethernet && d.connected() && d.gateway.is_none()) {
        return Some(Vec::new());
    }
    repair::candidates().map_err(|e| tracing::warn!("NetworkManager: {e}")).ok()
}

fn read_traffic(status: Option<&Status>) -> Vec<(String, (u64, u64))> {
    if private_bus() {
        return Vec::new();
    }
    status.into_iter().flat_map(|s| &s.devices).filter(|d| d.kind == Kind::Ethernet).filter_map(|d| nm::traffic(&d.interface).map(|totals| (d.interface.clone(), totals))).collect()
}

fn read_extra(status: Option<&Status>) -> Extra {
    let devices: Vec<&Device> = status.map(|s| s.devices.iter().collect()).unwrap_or_default();
    // A simulated adapter can have the same name as a host interface.
    // The private bus has no kernel traffic counters or queues of its own.
    let local = if private_bus() { &[] } else { devices.as_slice() };
    Extra {
        conf: NetConf::read(),
        hosts: Some(HostsFile::read().map(|(f, text)| (f.hosts(), text)).map_err(|e| e.to_string())),
        shaping: local.iter().map(|d| (d.interface.clone(), shaping::read(&d.interface).unwrap_or_default())).collect(),
        traffic: read_traffic(status),
        ipv4: devices
            .iter()
            .filter(|d| d.kind == Kind::Ethernet)
            .map(|d| {
                let profile = nm::profile_of(&d.path).ok().flatten();
                let ipv4 = profile.as_deref().and_then(|p| nm::profile_addressing(p).ok()).unwrap_or_default();
                (d.path.clone(), profile, ipv4)
            })
            .collect(),
        vpns: nm::vpns().unwrap_or_default(),
        hotspot: nm::hotspot().ok().flatten(),
        repairs: status.and_then(read_repairs),
        last_repair: None,
    }
}

/// What the links are, as far as what [`Extra`] reads follows them: each
/// device's state and connection, and the connections up (VPNs too).
fn links_key(status: &Option<Result<Status, String>>) -> Vec<(String, u32, Option<String>)> {
    match status {
        Some(Ok(s)) => {
            let mut key: Vec<_> = s.devices.iter().map(|d| (d.path.clone(), d.state, d.connection.clone())).collect();
            key.extend(nm::active_connections().unwrap_or_default().into_iter().map(|a| (a, 0, None)));
            key
        }
        _ => Vec::new(),
    }
}

#[derive(Default)]
struct Shared {
    traffic_readers: usize,
    /// None until first read; Err when NetworkManager isn't there.
    status: Option<Result<Status, String>>,
    extra: Extra,
    busy: bool,
    error: Option<String>,
    /// What the last change did, when there's something to say.
    done: Option<String>,
}

struct Link {
    shared: Arc<Mutex<Shared>>,
    tx: Sender<Request>,
}

/// How often to ask the Wi-Fi adapter for a fresh look around.
const SCAN_EVERY: Duration = Duration::from_secs(30);

/// NetworkManager's worker (one for the app), telling the windows
/// through `proxy` when anything changes.
fn link(proxy: olo_kit::Proxy) -> &'static Link {
    static LINK: OnceLock<Link> = OnceLock::new();
    LINK.get_or_init(|| {
        let shared: Arc<Mutex<Shared>> = Default::default();
        if fake_networks() {
            shared.lock().unwrap().status = Some(Ok(fake_status()));
        }
        let (tx, rx) = channel::<Request>();
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("network".into())
            .spawn(move || {
                let wake = || proxy.send(Msg::Redraw);
                if fake_networks() {
                    return fake_worker(&sh, &wake, &rx);
                }
                let mut refresh_routes = false;
                let mut scanned: Option<Instant> = None;
                let mut admin = admin::Admin::default();
                let mut links: Option<Vec<(String, u32, Option<String>)>> = None;
                loop {
                    let status = nm::status().map_err(|e| e.to_string());
                    if let Ok(s) = &status
                        && s.wireless_enabled
                        && scanned.is_none_or(|t| t.elapsed() > SCAN_EVERY)
                    {
                        for d in s.devices.iter().filter(|d| d.kind == Kind::Wifi) {
                            let _ = nm::scan(&d.path);
                        }
                        scanned = Some(Instant::now());
                    }
                    let status = Some(status);
                    // What the other tabs show, as the links change.
                    let key = links_key(&status);
                    let current = status.as_ref().and_then(|s| s.as_ref().ok());
                    let extra = (links.as_ref() != Some(&key)).then(|| read_extra(current));
                    links = Some(key);
                    // A renewed lease can change the router without changing the
                    // profile or even the address. Read it only on a signal.
                    let routes = (refresh_routes && extra.is_none()).then(|| current.and_then(read_repairs));
                    // Use the existing status wakeup. Traffic can change
                    // without a new address, connection or route.
                    let traffic_visible = extra.is_none() && sh.lock().unwrap().traffic_readers != 0;
                    let traffic = traffic_visible.then(|| read_traffic(current));
                    refresh_routes = false;
                    let changed = {
                        let mut s = sh.lock().unwrap();
                        let mut extra_changed = extra.is_some_and(|e| std::mem::replace(&mut s.extra, e) != s.extra);
                        if let Some(traffic) = traffic
                            && traffic != s.extra.traffic
                        {
                            s.extra.traffic = traffic;
                            extra_changed = true;
                        }
                        if let Some(routes) = routes
                            && routes != s.extra.repairs
                        {
                            s.extra.repairs = routes;
                            s.extra.last_repair = None;
                            extra_changed = true;
                        }
                        (std::mem::replace(&mut s.status, status.clone()) != status) | extra_changed
                    };
                    if changed {
                        wake();
                    }
                    let req = match rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(r) => r,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    if matches!(req, Request::Routes) {
                        refresh_routes = true;
                        continue;
                    }
                    if matches!(req, Request::EndAdmin) {
                        admin.end();
                        continue;
                    }
                    {
                        let mut s = sh.lock().unwrap();
                        s.busy = true;
                        s.done = None;
                    }
                    wake();
                    let mut done = None;
                    let mut notice = None;
                    // The root helper's own words, when it said no.
                    let mut said: Option<String> = None;
                    // (The same error as the other requests', large or not.)
                    #[allow(clippy::result_large_err)]
                    let mut ask = |request: serde_json::Value| {
                        admin.ask(&request).map_err(|e| {
                            said = Some(e.clone());
                            (olo_system::Error::Failure(e), "")
                        })
                    };
                    let r = match req {
                        Request::EndAdmin | Request::Routes => Ok(()),
                        Request::Repair(candidate) => {
                            let result = match repair::attempt(&candidate, false) {
                                Ok(Outcome::Submitted) => Some(RepairNotice::Submitted),
                                Ok(Outcome::Blocked) => Some(RepairNotice::Blocked),
                                Ok(Outcome::Obsolete) => None,
                                Err(e) => {
                                    tracing::warn!("NetworkManager: {e}");
                                    Some(RepairNotice::Failed)
                                }
                            };
                            notice = result.map(|r| (*candidate, r));
                            Ok(())
                        }
                        Request::VpnUp(p) => nm::vpn_up(&p).map_err(|e| (e, tr("The VPN couldn’t be connected."))),
                        Request::Deactivate(a) => nm::deactivate(&a).map_err(|e| (e, tr("It couldn’t be disconnected."))),
                        Request::Delete(p) => nm::delete_profile(&p).map_err(|e| (e, tr("The VPN couldn’t be removed."))),
                        Request::ImportWireguard(path) => {
                            let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                            done = Some(olo_kit::tr!("“{}” is imported.", name));
                            match std::fs::read_to_string(&path) {
                                Ok(text) => nm::import_wireguard(&name, &text).map_err(|e| {
                                    said = Some(match &e {
                                        olo_system::Error::Failure(why) => olo_kit::tr!("It isn’t a WireGuard configuration: {}.", why),
                                        _ => olo_kit::words::tr("The VPN couldn’t be saved.").to_owned(),
                                    });
                                    (e, "")
                                }),
                                Err(e) => Err((olo_system::Error::Failure(e.to_string()), olo_kit::words::tr_keyed("The file couldn't be read.", "The file couldn’t be read."))),
                            }
                        }
                        Request::StartHotspot { device, ssid, password } => nm::start_hotspot(&device, &ssid, &password).map_err(|e| (e, tr("The hotspot couldn’t be started."))),
                        Request::Connect(dev) => nm::connect(&dev).map_err(|e| (e, tr("The link couldn’t be connected."))),
                        Request::Addressing { device, profile, ipv4 } => {
                            // As this account, as NetworkManager lets it; else
                            // as root.
                            let own = nm::update_profile(&profile, |s| nm::set_addressing_in(s, &ipv4)).and_then(|_| nm::reapply(&device));
                            match own {
                                Err(olo_system::Error::MethodError(name, ..)) if name.as_str().ends_with("PermissionDenied") => {
                                    ask(serde_json::json!({ "profile": { "profile": profile, "ipv4": ipv4, "device": device } }))
                                }
                                r => r.map_err(|e| (e, tr("The connection couldn’t be changed."))),
                            }
                        }
                        Request::Conf(c) => {
                            done = Some(tr("Applied.").to_owned());
                            ask(serde_json::json!({ "conf": c }))
                        }
                        Request::Hosts { text, was } => {
                            done = Some(olo_kit::words::tr("Saved to /etc/hosts.").to_owned());
                            ask(serde_json::json!({ "hosts": { "text": text, "was": was } }))
                        }
                        Request::Shape { interface, shaping } => {
                            done = Some(if shaping.is_on() { olo_kit::tr!("Shaping {}.", interface) } else { olo_kit::tr!("{} isn’t shaped.", interface) });
                            ask(serde_json::json!({ "shape": { "interface": interface, "shaping": shaping } }))
                        }
                        Request::Wireless(on) => nm::set_wireless_enabled(on).map_err(|e| (e, tr("Wi-Fi couldn’t be turned on or off."))),
                        Request::Join(dev, net, mut pw) => {
                            let r = nm::join(&dev, &net, pw.as_deref()).map_err(|e| (e, tr("The network couldn’t be joined.")));
                            if let Some(pw) = pw.as_mut() {
                                // SAFETY: zero bytes keep the string valid UTF-8.
                                unsafe { pw.as_bytes_mut().fill(0) };
                            }
                            r
                        }
                        Request::JoinEnterprise(dev, net, mut e) => {
                            let r = nm::join_enterprise(&dev, &net, &e).map_err(|e| (e, tr("The network couldn’t be joined.")));
                            for secret in [&mut e.password, &mut e.key_password] {
                                // SAFETY: zero bytes keep the string valid UTF-8.
                                unsafe { secret.as_bytes_mut().fill(0) };
                            }
                            r
                        }
                        Request::Disconnect(dev) => nm::disconnect(&dev).map_err(|e| (e, tr("The network couldn’t be left."))),
                        Request::Forget(ssid) => nm::forget(&ssid).map_err(|e| (e, tr("The network couldn’t be forgotten."))),
                    };
                    let ok = r.is_ok();
                    let error = r.err().map(|(e, what)| {
                        tracing::warn!("NetworkManager: {e}");
                        said.take().unwrap_or_else(|| what.to_owned())
                    });
                    // What the change changed, read at once.
                    let status = nm::status().map_err(|e| e.to_string());
                    let mut extra = read_extra(status.as_ref().ok());
                    // Reapply only submits a request. Show the outcome while the
                    // same lease still lacks a route. Never infer success from it.
                    extra.last_repair = notice.filter(|(c, _)| extra.repairs.as_ref().is_some_and(|repairs| repairs.contains(c)));
                    let status = Some(status);
                    links = Some(links_key(&status));
                    let mut s = sh.lock().unwrap();
                    s.busy = false;
                    s.error = error;
                    s.done = done.filter(|_| ok);
                    s.extra = extra;
                    s.status = status;
                    drop(s);
                    wake();
                }
            })
            .expect("thread");
        Link { shared, tx }
    })
}

/// `OLO_FAKE_NETWORKS=1` (debug builds): made-up Wi-Fi networks, so
/// the panel and the enterprise sheet can be tried headless without
/// touching NetworkManager or showing the networks around the machine.
/// Tests have them unless they name a bus of their own in `OLO_NM_BUS`. An
/// empty value, or one that isn't text, names none: `olo_system` would go to
/// this computer's NetworkManager with it.
fn fake_networks() -> bool {
    (cfg!(test) && !private_bus()) || (cfg!(debug_assertions) && std::env::var_os("OLO_FAKE_NETWORKS").is_some())
}

fn private_bus() -> bool {
    std::env::var("OLO_NM_BUS").is_ok_and(|address| !address.is_empty())
}

fn fake_status() -> Status {
    let net = |ssid: &str, strength, secure, enterprise| Network { ssid: ssid.into(), strength, secure, enterprise, key_mgmt: "wpa-psk", ap: format!("/ap/{ssid}"), active: false, known: false };
    Status {
        primary: None,
        primary_device: None,
        primary_ipv6: false,
        wireless_enabled: true,
        wireless_hardware: true,
        devices: vec![Device {
            path: "/fake/wlan0".into(),
            interface: "wlan0".into(),
            kind: Kind::Wifi,
            state: 30,
            reason: 0,
            hw_address: "02:00:00:00:00:01".into(),
            connection: None,
            addresses: Vec::new(),
            gateway: None,
            dns: Vec::new(),
            speed: None,
        }],
        networks: vec![net("Olo Campus", 90, true, true), net("Olo Home", 70, true, false), net("Olo Guest", 40, false, false)],
        portal: None,
    }
}

fn fake_worker(sh: &Arc<Mutex<Shared>>, wake: &dyn Fn(), rx: &std::sync::mpsc::Receiver<Request>) {
    let mut status = fake_status();
    loop {
        sh.lock().unwrap().status = Some(Ok(status.clone()));
        wake();
        let Ok(req) = rx.recv() else { return };
        let joined = match req {
            Request::Join(_, n, _) => Some(n.ssid),
            Request::JoinEnterprise(_, n, e) => {
                tracing::info!(
                    "fake join of {}: {:?}",
                    n.ssid,
                    nm::enterprise_settings(&Enterprise { password: "…".into(), key_password: String::new(), ..*e }).get("802-1x").map(|x| x.keys().collect::<Vec<_>>())
                );
                Some(n.ssid)
            }
            Request::Disconnect(_) => {
                status.networks.iter_mut().for_each(|n| n.active = false);
                None
            }
            Request::Forget(ssid) => {
                status.networks.iter_mut().filter(|n| n.ssid == ssid).for_each(|n| n.known = false);
                None
            }
            Request::Wireless(on) => {
                status.wireless_enabled = on;
                None
            }
            _ => None,
        };
        if let Some(ssid) = joined {
            for n in &mut status.networks {
                n.active = n.ssid == ssid;
                n.known |= n.active;
            }
            let d = &mut status.devices[0];
            d.state = 100;
            d.connection = Some(ssid);
        }
    }
}

pub struct State {
    list: ListModel,
    /// The selected network's name (the list reorders as signals change).
    selected: Option<String>,
    password: Child<TextField>,
    device: usize,
    link: &'static Link,
    /// A panel owns its subscription. Closing it stops the route listener.
    _routes: Option<nm::repair_worker::Watch>,
    reading_traffic: bool,
    eth: ethernet::Edit,
    order: order::Edit,
    dns: dns::Edit,
    hosts: hosts_tab::Edit,
    shape: shaping_tab::Edit,
    vpn: vpn::Edit,
    hotspot_name: Child<TextField>,
    hotspot_password: Child<TextField>,
}

impl Drop for State {
    /// The panel closed: the root helper, if it was started, let go.
    fn drop(&mut self) {
        if self.reading_traffic {
            self.link.shared.lock().unwrap().traffic_readers -= 1;
        }
        let _ = self.link.tx.send(Request::EndAdmin);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Wifi,
    Ethernet,
    Vpn,
    Order,
    Dns,
    Hosts,
    Shaping,
    Details,
}

impl State {
    pub fn clear_result(&self) {
        let mut sh = self.link.shared.lock().unwrap();
        sh.done = None;
        sh.error = None;
    }

    pub fn has_actions(&self, section: Page) -> bool {
        let sh = self.link.shared.lock().unwrap();
        let Some(Ok(status)) = &sh.status else { return false };
        match section {
            Page::Ethernet => status.devices.iter().any(|d| d.kind == Kind::Ethernet),
            Page::Order | Page::Dns => true,
            Page::Hosts => matches!(sh.extra.hosts, Some(Ok(_))),
            Page::Shaping => status.devices.iter().any(|d| d.kind != Kind::Other),
            _ => false,
        }
    }
}

fn field(cx: &mut Cx<PanelView>, hint: &str) -> Child<TextField> {
    // (The panel's own words, found by what they say: copied into a
    // String they were never looked up.)
    let hint = olo_kit::words::of_text(hint);
    let f = crate::form::text_field(cx, |f| f.hint(hint));
    cx.subscribe(&f, |_, e: &TextFieldEvent, cx| {
        if matches!(e, TextFieldEvent::Changed) {
            cx.notify();
        }
    });
    f
}

/// Label and value rows, the labels in their column as the kit's fields
/// and menus have theirs (on the left, the values at the divider).
fn rows(ui: &mut Ui, divider: f32, rows: &[(&str, String)]) {
    let lines: Vec<_> = rows.iter().map(|(label, value)| labelled(divider, label, StringView::new(value.clone()))).collect();
    ui.add(div().flex().flex_col().gap(px(m::STACK)).children(lines));
}

/// A link behind a captive portal (`nm::Portal`): its sign-in page a
/// click away (Open Sign-In Page, and the page itself when the network
/// names it: NetworkManager's check address isn't worth showing). Opened
/// in the default browser, NetworkManager asked to check again while it
/// is, so "sign-in needed" goes once it lets traffic through.
fn portal_line(portal: &nm::Portal) -> Element {
    let (p, q) = (portal.clone(), portal.clone());
    let mut row = div().flex().flex_row().items_center().gap(px(m::SPACING)).child(Button::new("Open Sign-In Page").on_click(move |_, _| nm::open_portal(&p)));
    if portal.named {
        let shown = portal.url.split_once("://").map_or(portal.url.as_str(), |(_, rest)| rest).trim_end_matches('/').to_owned();
        row = row.child(div().min_w(px(0.0)).child(LinkButton::new(shown).id("portal-page").on_click(move |_, _| nm::open_portal(&q))));
    }
    row.into_element()
}

/// What a connected link says of itself behind a captive portal.
const SIGN_IN_NEEDED: &str = "sign-in needed";

/// `label` in the label column, `then` from the divider on.
fn labelled(divider: f32, label: &str, then: impl IntoElement) -> Element {
    div().flex().flex_row().items_center().child(div().w(px(divider)).flex_shrink_0().child(StringView::new(olo_kit::words::of_text(label)))).child(div().flex_1().min_w(px(0.0)).child(then))
}

impl State {
    pub fn new(cx: &mut Cx<PanelView>) -> State {
        let password = crate::form::text_field(cx, |f| f.password(true));
        // Return joins, once the password can be one.
        cx.subscribe(&password, |v, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => {
                if let Some(st) = state_of(v) {
                    st.join(cx);
                }
                cx.notify();
            }
            TextFieldEvent::Changed => cx.notify(),
            _ => {}
        });
        let link = link(olo_kit::proxy());
        let routes = if fake_networks() {
            None
        } else {
            nm::repair_worker::watch(move || {
                let _ = link.tx.send(Request::Routes);
            })
            .map_err(|e| tracing::warn!("NetworkManager: {e}"))
            .ok()
        };
        State {
            list: ListModel::new(false),
            selected: None,
            password,
            device: 0,
            link,
            _routes: routes,
            reading_traffic: false,
            eth: ethernet::Edit::new(cx),
            order: order::Edit::new(cx),
            dns: dns::Edit::new(cx),
            hosts: hosts_tab::Edit::new(cx),
            shape: shaping_tab::Edit::new(cx),
            vpn: vpn::Edit::new(cx),
            hotspot_name: {
                let f = field(cx, "Network name");
                let name = if fake_networks() { "Studio".to_owned() } else { host_name() };
                f.update(cx, |f, cx| f.set_text(name, cx));
                f
            },
            hotspot_password: {
                let f = field(cx, "8+ characters");
                f.update(cx, |f, cx| f.set_password(true, cx));
                f
            },
        }
    }

    fn clear_password(&mut self, cx: &mut WindowCx) {
        self.password.update(cx, |f, cx| f.clear_secret(cx));
    }

    /// Join (or open the sheet for) the network chosen, if it can be.
    fn join(&mut self, cx: &mut Cx<PanelView>) {
        let (status, busy) = {
            let sh = self.link.shared.lock().unwrap();
            (sh.status.clone(), sh.busy)
        };
        let Some(Ok(status)) = status else { return };
        let Some(dev) = status.devices.iter().find(|d| d.kind == Kind::Wifi) else { return };
        let Some(net) = self.selected.as_ref().and_then(|s| status.networks.iter().find(|n| n.ssid == *s)).cloned() else { return };
        if busy || net.active {
            return;
        }
        let needs_password = net.secure && !net.known && !net.enterprise;
        let needs_sheet = net.enterprise && !net.known;
        if needs_sheet {
            open_sheet(self.link, dev.path.clone(), net);
            return;
        }
        let pw = needs_password.then(|| self.password.read(cx).text().to_owned());
        // WPA passwords are 8 to 63 characters.
        if pw.as_ref().is_some_and(|p| !(8..=63).contains(&p.len())) {
            return;
        }
        let _ = self.link.tx.send(Request::Join(dev.path.clone(), net, pw));
        self.clear_password(cx);
    }
}

fn state_of(v: &mut PanelView) -> Option<&mut State> {
    match &mut v.state {
        panel::State::Network(st) => Some(st),
        _ => None,
    }
}

pub fn ui(ui: &mut Ui, st: &mut State, section: Page) {
    ui.small_notes(true);
    let (status, extra, busy, error, done) = {
        let mut sh = st.link.shared.lock().unwrap();
        if st.reading_traffic != (section == Page::Ethernet) {
            st.reading_traffic = section == Page::Ethernet;
            if st.reading_traffic {
                sh.traffic_readers += 1;
            } else {
                sh.traffic_readers -= 1;
            }
        }
        (sh.status.clone(), sh.extra.clone(), sh.busy, sh.error.clone(), sh.done.clone())
    };
    let status = match status {
        None => return ui.add(EmptyState::new("Looking for network devices…").icon("network-prefs")),
        Some(Err(_)) => return ui.add(EmptyState::new("NetworkManager isn’t running.").icon("network-prefs")),
        Some(Ok(s)) => s,
    };
    match section {
        Page::Wifi => {
            wifi(ui, st, &status, busy);
            hotspot(ui, st, &status, &extra, busy);
        }
        Page::Ethernet => ethernet::ui(ui, st, &status, &extra, busy),
        Page::Vpn => vpn::ui(ui, st, &extra, busy),
        Page::Order => order::ui(ui, st, &status, &extra, busy),
        Page::Dns => dns::ui(ui, st, &status, &extra, busy),
        Page::Hosts => hosts_tab::ui(ui, st, &extra, busy),
        Page::Shaping => shaping_tab::ui(ui, st, &status, &extra, busy),
        Page::Details => details(ui, st, &status, &extra),
    }
    if busy {
        ui.note("Working…");
    } else if let Some(e) = error {
        ui.problem_note(e);
    } else if let Some(d) = done {
        ui.note(d);
    }
}

// ---- Wi-Fi ---------------------------------------------------------------------

fn wifi(ui: &mut Ui, st: &mut State, status: &Status, busy: bool) {
    let link = st.link;
    let Some(dev) = status.devices.iter().find(|d| d.kind == Kind::Wifi).cloned() else {
        ui.note("There’s no Wi-Fi adapter.");
        return;
    };
    let text = if !status.wireless_hardware {
        olo_kit::words::tr("Turned off by the hardware switch.").to_owned()
    } else if !status.wireless_enabled {
        olo_kit::words::tr("Off").to_owned()
    } else if let (true, Some(name)) = (dev.connected(), &dev.connection) {
        let behind = status.portal.as_ref().is_some_and(|p| p.device == dev.path);
        if name == "Olo Hotspot" {
            olo_kit::words::tr("Making a hotspot (below)").to_owned()
        } else if behind {
            olo_kit::tr!("Connected to “{}”: {}", name, olo_kit::words::tr(SIGN_IN_NEEDED))
        } else {
            olo_kit::tr!("Connected to “{}”", name)
        }
    } else if dev.state == 120 || (dev.state == 30 && dev.failure().is_some()) {
        olo_kit::words::tr(dev.failure().unwrap_or("Couldn’t connect")).to_owned()
    } else {
        olo_kit::words::tr(dev.state_text()).to_owned()
    };
    ui.add(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::SPACING * 3.0))
            // (As tall as the line beside it: their middles one, the two
            // level at 1.25×.)
            .child(CheckBox::new("Wi-Fi", status.wireless_enabled).height(m::CONTROL_HEIGHT).enabled(status.wireless_hardware && !busy).on_toggle(move |on, _| {
                let _ = link.tx.send(Request::Wireless(*on));
            }))
            .child(StringView::new(text).dim(true)),
    );
    if let Some(p) = status.portal.as_ref().filter(|p| p.device == dev.path) {
        ui.add(portal_line(p));
    }
    if !status.wireless_enabled {
        return;
    }

    let nets = status.networks.clone();
    // Keep the selection on the same network as the list reorders.
    let at = st.selected.as_ref().and_then(|s| nets.iter().position(|n| n.ssid == *s));
    {
        let mut l = st.list.state_mut();
        l.selected.clear();
        if let Some(i) = at {
            l.select(i);
        }
    }
    let columns = vec![Column::new("", 22.0), Column::new("Network", 190.0), Column::new("Security", 152.0), Column::new("Signal", 50.0)];
    let cells = nets.clone();
    let model = st.list.clone();
    let ssids: Vec<String> = nets.iter().map(|n| n.ssid.clone()).collect();
    let pick = ui.on_view(move |v, _: &(), cx| {
        let row = model.state().single();
        if let Some(st) = state_of(v) {
            st.selected = row.and_then(|i| ssids.get(i).cloned());
            st.clear_password(cx);
        }
        cx.notify();
    });
    let open = ui.on_view(|v, _: &usize, cx| {
        if let Some(st) = state_of(v) {
            st.join(cx);
        }
        cx.notify();
    });
    let list = ColumnListView::new(ui.cx, "networks", &st.list, columns, nets.len(), move |_: &PanelView, cell, g| {
        let n = &cells[cell.row];
        match cell.column {
            0 if n.active => check(g, cell.bounds, cell.text_color),
            1 => cell.text(g, n.ssid.clone()),
            2 => cell.text(
                g,
                olo_kit::words::tr(match (n.enterprise, n.secure, n.known) {
                    (true, ..) => "Enterprise",
                    (_, true, true) => "Secured, saved",
                    (_, true, false) => "Secured",
                    (_, false, true) => "Open, saved",
                    (_, false, false) => "Unsecured",
                }),
            ),
            3 => bars(g, cell.bounds, n.strength, cell.text_color),
            _ => {}
        }
    })
    .on_select(move |_window, cx| pick(&(), cx))
    .on_open(open);
    ui.add(div().flex_1().min_h(px(90.0)).child(list));
    let Some(net) = at.and_then(|i| nets.get(i)).cloned() else {
        ui.note("Choose a network to join it.");
        return;
    };
    let needs_password = net.secure && !net.known && !net.active && !net.enterprise;
    // A new enterprise network asks for more than fits here: a sheet.
    let needs_sheet = net.enterprise && !net.known && !net.active;
    if needs_password {
        ui.add(TextControl::new(ui.cx, &st.password).label("Password:").divider(72.0));
    }
    let mut row: Vec<Element> = Vec::new();
    if net.active {
        let path = dev.path.clone();
        row.push(
            Button::new("Disconnect")
                .enabled(!busy)
                .on_click(move |_, _| {
                    let _ = link.tx.send(Request::Disconnect(path.clone()));
                })
                .into_element(),
        );
    } else {
        // WPA passwords are 8 to 63 characters.
        let ready = !needs_password || (8..=63).contains(&st.password.read(ui.cx).text().len());
        let label = if needs_sheet { "Join…" } else { "Join" };
        let join = ui.on_click_view(|v, cx| {
            if let Some(st) = state_of(v) {
                st.join(cx);
            }
            cx.notify();
        });
        row.push(Button::new(label).default(true).enabled(ready && !busy).on_click(join).into_element());
    }
    if net.known {
        let ssid = net.ssid.clone();
        row.push(
            Button::new("Forget")
                .enabled(!busy)
                .on_click(move |_, _| {
                    let _ = link.tx.send(Request::Forget(ssid.clone()));
                })
                .into_element(),
        );
    }
    ui.add(div().flex().flex_row().gap(px(m::SPACING)).children(row));
}

// ---- Hotspot ---------------------------------------------------------------------

/// This computer's name, for its hotspot's.
fn host_name() -> String {
    let mut b = [0u8; 64];
    // SAFETY: into a buffer of its length.
    let ok = unsafe { libc::gethostname(b.as_mut_ptr() as *mut libc::c_char, b.len()) } == 0;
    let n = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    if ok { String::from_utf8_lossy(&b[..n]).split('.').next().unwrap_or_default().to_owned() } else { String::new() }
}

/// The Wi-Fi tab's hotspot: this computer's connection shared as a Wi-Fi
/// network of its own (WPA2), or, while it is, what it's called and Stop.
fn hotspot(ui: &mut Ui, st: &mut State, status: &Status, extra: &Extra, busy: bool) {
    let Some(dev) = status.devices.iter().find(|d| d.kind == Kind::Wifi).cloned() else { return };
    if !status.wireless_enabled {
        return;
    }
    let link = st.link;
    let (name, password) = (&st.hotspot_name, &st.hotspot_password);
    ui.settings_section("Hotspot", |ui| match &extra.hotspot {
        Some(h) => {
            let active = h.active.clone();
            ui.add(div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().child(StringView::new(olo_kit::tr!("Sharing this computer’s connection as “{}”.", h.ssid)))).child(
                Button::new("Stop").enabled(!busy).on_click(move |_, _| {
                    let _ = link.tx.send(Request::Deactivate(active.clone()));
                }),
            ));
        }
        None => {
            let ready = !name.read(ui.cx).text().trim().is_empty() && (8..=63).contains(&password.read(ui.cx).text().len());
            let device = dev.path.clone();
            let start = ui.on_click_view(move |v, cx| {
                let Some(st) = state_of(v) else { return };
                let ssid = st.hotspot_name.read(cx).text().trim().to_owned();
                let pw = st.hotspot_password.read(cx).text().to_owned();
                let _ = link.tx.send(Request::StartHotspot { device: device.clone(), ssid, password: pw });
            });
            let divider = crate::form::divider_for(&["Name:", "Password:"]);
            ui.add(TextControl::new(ui.cx, name).label("Name:").divider(divider));
            ui.add(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(div().flex_1().min_w_0().child(TextControl::new(ui.cx, password).label("Password:").divider(divider)))
                    .child(Button::new("Start").enabled(ready && !busy).on_click(start)),
            );
            ui.note("Starting a hotspot disconnects this adapter from Wi-Fi.");
        }
    });
}

// ---- Enterprise sheet ------------------------------------------------------------

/// Joining a WPA-Enterprise (802.1X) network: method, credentials and how
/// to trust the server, as macOS asks. A window of its own over the
/// panel's.
pub struct EnterpriseForm {
    link: &'static Link,
    device: String,
    net: Network,
    eap: usize,
    inner: usize,
    /// System certificates, a file, or don't verify.
    ca: usize,
    ca_file: Option<PathBuf>,
    client_cert: Option<PathBuf>,
    private_key: Option<PathBuf>,
    identity: Child<TextField>,
    password: Child<TextField>,
    key_password: Child<TextField>,
    anonymous: Child<TextField>,
    domain: Child<TextField>,
}

pub const SHEET_WIDTH: f32 = 440.0;

/// Certificates and keys, as PEM, DER or PKCS#12.
pub const CERT_TYPES: &[&str] = &["pem", "crt", "cer", "der", "key", "p12", "pfx"];
const SHEET_DIVIDER: f32 = 132.0;

/// The sheet for joining `net` (one per network: an open one comes forward).
fn open_sheet(link: &'static Link, device: String, net: Network) {
    let title = olo_kit::tr!("Join “{}”", net.ssid);
    // (As tall as its rows: they come and go with the method chosen.)
    let options = WindowOptions { fixed: true, ..WindowOptions::new(title, SHEET_WIDTH, 200.0).dialog() };
    olo_kit::open_window(options, move |cx| {
        cx.activate_window();
        let field = |cx: &mut Cx<EnterpriseForm>, hint: &'static str, password: bool| {
            let f = olo_kit::widgets::text_field(cx, |f| f.hint(hint).password(password));
            cx.subscribe(&f, |form: &mut EnterpriseForm, e: &TextFieldEvent, cx| match e {
                TextFieldEvent::Entered => form.join(cx),
                TextFieldEvent::Changed => cx.notify(),
                _ => {}
            });
            f
        };
        let identity = field(cx, "", false);
        identity.focus(cx);
        EnterpriseForm {
            link,
            device,
            net,
            eap: 0,
            inner: 0,
            ca: 0,
            ca_file: None,
            client_cert: None,
            private_key: None,
            password: field(cx, "", true),
            key_password: field(cx, "", true),
            anonymous: field(cx, "Optional", false),
            domain: field(cx, "Optional, e.g. example.edu", false),
            identity,
        }
    });
}

impl EnterpriseForm {
    fn enterprise(&self, cx: &WindowCx) -> Enterprise {
        let eap = nm::Eap::ALL[self.eap.min(2)];
        let inner = eap.inner().get(self.inner).or(eap.inner().first()).map(|s| s.to_string()).unwrap_or_default();
        Enterprise {
            eap,
            inner,
            identity: self.identity.read(cx).text().to_owned(),
            password: self.password.read(cx).text().to_owned(),
            anonymous_identity: self.anonymous.read(cx).text().to_owned(),
            ca: match self.ca {
                0 => nm::CaCert::System,
                1 => nm::CaCert::File(self.ca_file.clone().unwrap_or_default()),
                _ => nm::CaCert::None,
            },
            domain: if self.ca == 2 { String::new() } else { self.domain.read(cx).text().to_owned() },
            client_cert: self.client_cert.clone(),
            private_key: self.private_key.clone(),
            key_password: self.key_password.read(cx).text().to_owned(),
        }
    }

    fn join(&mut self, cx: &mut Cx<Self>) {
        let e = self.enterprise(cx);
        if !e.ready() {
            return;
        }
        let _ = self.link.tx.send(Request::JoinEnterprise(self.device.clone(), self.net.clone(), Box::new(e)));
        self.clear_secrets(cx);
        cx.close_window();
    }

    fn clear_secrets(&mut self, cx: &mut WindowCx) {
        for f in [&self.password, &self.key_password] {
            f.update(cx, |f, cx| f.clear_secret(cx));
        }
    }

    /// The file panel for one of the sheet's files.
    fn choose(&self, which: u8, cx: &mut Cx<Self>) {
        let title = match which {
            0 => "Choose a CA Certificate",
            1 => "Choose Your Certificate",
            _ => "Choose Your Private Key",
        };
        let dir = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        // (Its answer comes on the panel's own looper.)
        let to = cx.messenger();
        file_panel::show(title, FilePanel::open(dir).types(CERT_TYPES), move |a| {
            if let PanelResult::Chosen(path) = a.result {
                to.send((which, path));
            }
        });
    }
}

impl View for EnterpriseForm {
    /// A file chosen for the sheet: which, and its path.
    type Message = (u8, PathBuf);

    fn message(&mut self, (which, path): (u8, PathBuf), cx: &mut Cx<Self>) {
        match which {
            0 => self.ca_file = Some(path),
            1 => self.client_cert = Some(path),
            _ => self.private_key = Some(path),
        }
        cx.notify();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let eap = nm::Eap::ALL[self.eap.min(2)];
        fn set(cx: &Cx<EnterpriseForm>, f: fn(&mut EnterpriseForm, usize)) -> impl Fn(&usize, &mut WindowCx) + 'static {
            cx.listener(move |form: &mut EnterpriseForm, i: &usize, cx| {
                f(form, *i);
                cx.notify();
            })
        }
        let mut col = div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET));
        col = col.child(StringView::new(olo_kit::tr!("“{}” is an enterprise network.", self.net.ssid)));
        let eaps: Vec<SharedString> = nm::Eap::ALL.iter().map(|e| SharedString::from(e.name())).collect();
        col = col.child(MenuField::new("ent-eap", eaps, self.eap).label("Security:").divider(SHEET_DIVIDER).on_change(set(cx, |f, i| f.eap = i)));
        let file_row = |label: &'static str, path: Option<&std::path::Path>, which: u8, cx: &mut Cx<Self>| {
            let name = path.and_then(|p| p.file_name()).map_or_else(|| olo_kit::words::tr("None").to_owned(), |n| n.to_string_lossy().into_owned());
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().w(px(SHEET_DIVIDER)).flex_shrink_0().child(StringView::new(label)))
                .child(div().flex_1().child(StringView::new(name).dim(path.is_none())))
                .child(Button::new("Choose…").on_click(cx.listener(move |f: &mut EnterpriseForm, _: &ClickEvent, cx| f.choose(which, cx))))
        };
        if eap == nm::Eap::Tls {
            col = col.child(TextControl::new(cx, &self.identity).label("Identity:").divider(SHEET_DIVIDER));
            col = col.child(file_row("Certificate:", self.client_cert.as_deref(), 1, cx));
            col = col.child(file_row("Private key:", self.private_key.as_deref(), 2, cx));
            col = col.child(TextControl::new(cx, &self.key_password).label("Key password:").divider(SHEET_DIVIDER));
        } else {
            let names: Vec<SharedString> = eap.inner().iter().map(|i| SharedString::from(inner_name(i))).collect();
            self.inner = self.inner.min(names.len().saturating_sub(1));
            col = col.child(MenuField::new("ent-inner", names, self.inner).label("Authentication:").divider(SHEET_DIVIDER).on_change(set(cx, |f, i| f.inner = i)));
            col = col.child(TextControl::new(cx, &self.identity).label("Username:").divider(SHEET_DIVIDER));
            col = col.child(TextControl::new(cx, &self.password).label("Password:").divider(SHEET_DIVIDER));
        }
        col = col.child(TextControl::new(cx, &self.anonymous).label("Anonymous identity:").divider(SHEET_DIVIDER));
        let cas: Vec<SharedString> = ["System certificates", "A certificate file", "Don’t verify"].into_iter().map(SharedString::from).collect();
        col = col.child(MenuField::new("ent-ca", cas, self.ca).label("CA certificate:").divider(SHEET_DIVIDER).on_change(set(cx, |f, i| f.ca = i)));
        if self.ca == 1 {
            col = col.child(file_row("", self.ca_file.as_deref(), 0, cx));
        }
        let verified = self.ca != 2;
        self.domain.update(cx, |f, cx| f.set_enabled(verified, cx));
        col = col.child(TextControl::new(cx, &self.domain).label("Domain:").divider(SHEET_DIVIDER));
        // Buttons at the bottom right, Join the default.
        let ready = self.enterprise(cx).ready();
        col = col.child(div().flex_1()).child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(m::SPACING))
                .child(Button::new("Cancel").on_click(cx.listener(|f: &mut EnterpriseForm, _: &ClickEvent, cx| {
                    f.clear_secrets(cx);
                    cx.close_window();
                })))
                .child(Button::new("Join").default(true).enabled(ready).on_click(cx.listener(|f: &mut EnterpriseForm, _: &ClickEvent, cx| f.join(cx)))),
        );
        col
    }
}

fn inner_name(nm_name: &str) -> &'static str {
    match nm_name {
        "mschapv2" => "MSCHAPv2",
        "mschap" => "MSCHAP",
        "gtc" => "GTC",
        "md5" => "MD5",
        "pap" => "PAP",
        "chap" => "CHAP",
        _ => "Other",
    }
}

/// The tick beside the network in use.
pub(super) fn check(g: &mut Painter, r: Bounds<Pixels>, color: Hsla) {
    let c0 = r.center();
    let at = |x: f32, y: f32| point(c0.x + px(x), c0.y + px(y));
    let mut path = PathBuilder::stroke(px(2.0));
    path.move_to(at(-4.5, 0.0));
    path.line_to(at(-1.5, 3.5));
    path.line_to(at(4.5, -4.0));
    if let Ok(p) = path.build() {
        g.paint_path(p, color);
    }
}

/// Four rising bars, lit to the signal's strength.
fn bars(g: &mut Painter, r: Bounds<Pixels>, strength: u8, color: Hsla) {
    let lit = match strength {
        0..=20 => 1,
        21..=45 => 2,
        46..=70 => 3,
        _ => 4,
    };
    // In whole device pixels, so they rise in even steps at every scale.
    let s = g.scale_factor();
    let d = |v: f32| (v * s).round();
    let (width, pitch, base, step) = (d(3.0), d(5.0), d(3.0), d(2.5));
    let (x0, bottom) = (d(f32::from(r.left()) + m::CELL_INSET), d(f32::from(r.center().y) + 5.0));
    for i in 0..4 {
        let (x, h) = (x0 + i as f32 * pitch, base + i as f32 * step);
        let bar = Bounds { origin: point(px(x / s), px((bottom - h) / s)), size: size(px(width / s), px(h / s)) };
        let fill = if i < lit { color } else { color.opacity(0.25) };
        style::fill_rect(g, bar, fill);
    }
}

// ---- Details -------------------------------------------------------------------

fn interface_name(d: &Device) -> SharedString {
    let kind = if d.kind == Kind::Wifi { "Wi-Fi" } else { "Ethernet" };
    olo_kit::tr!("{} ({})", d.interface, olo_kit::words::tr(kind)).into()
}

fn details(ui: &mut Ui, st: &mut State, status: &Status, extra: &Extra) {
    if status.devices.is_empty() {
        ui.note("There are no network interfaces.");
        return;
    }
    let names: Vec<SharedString> = status.devices.iter().map(interface_name).collect();
    st.device = st.device.min(names.len() - 1);
    // (On the 4-point grid, as Ethernet's.)
    const DIVIDER: f32 = 132.0;
    let pick = ui.on_view(|v, i: &usize, cx| {
        if let Some(st) = state_of(v) {
            st.device = *i;
        }
        cx.notify();
    });
    ui.add(MenuField::new("network-device", names, st.device).label("Interface:").divider(DIVIDER).on_change(pick));
    ui.add(separator());
    let d: &Device = &status.devices[st.device];
    let none = olo_kit::words::tr("None").to_owned();
    let repair = extra.candidate(d);
    let rows_of = [
        ("Status:", tr(if repair.is_some() { "No default IPv4 route" } else { d.state_text() }).to_owned()),
        ("Connection:", d.connection.clone().unwrap_or_else(|| none.clone())),
        ("IP address:", if d.addresses.is_empty() { none.clone() } else { d.addresses.join(", ") }),
        match repair {
            Some(c) => ("DHCP router:", c.router().to_string()),
            None => ("Router:", d.gateway.clone().unwrap_or_else(|| none.clone())),
        },
        ("DNS servers:", if d.dns.is_empty() { none.clone() } else { d.dns.join(", ") }),
        ("Hardware address:", if d.hw_address.is_empty() { none.clone() } else { d.hw_address.clone() }),
        ("Speed:", d.speed.map_or_else(|| olo_kit::words::tr("Unknown").to_owned(), nm::speed_text)),
    ];
    rows(ui, DIVIDER, &rows_of);
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::lint::{HANG_GUARD, own_program_with};

    /// A wired link and an empty hosts file. These tabs never submit the edits.
    fn network_fields(section: &str) -> olo_kit::WindowHandle<PanelView> {
        use crate::Panel;
        static WIRED: OnceLock<Link> = OnceLock::new();
        let link = WIRED.get_or_init(|| {
            let mut status = fake_status();
            let wired = &mut status.devices[0];
            wired.kind = Kind::Ethernet;
            wired.interface = "olo-test-no-adapter".into();
            let mut extra = Extra { hosts: Some(Ok((Vec::new(), String::new()))), ..Extra::default() };
            extra.ipv4.push((wired.path.clone(), Some("/fake/profile".into()), nm::Addressing::default()));
            Link { shared: Arc::new(Mutex::new(Shared { status: Some(Ok(status)), extra, ..Shared::default() })), tx: channel().0 }
        });
        crate::set_for_tests(crate::lint::fresh_prefs());
        let panel = Panel::Network;
        let at = panel.sections().iter().position(|s| s.name == section).unwrap();
        let (w, h) = panel.design();
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| {
            let mut v = PanelView::at(panel, at, olo_protocol::Settings::default(), cx);
            state_of(&mut v).unwrap().link = link;
            v
        });
        olo_kit::lint::settle(&window);
        window
    }

    fn enter(window: &olo_kit::WindowHandle<PanelView>, field: &'static str, text: &'static str) {
        crate::lint::click(window, "TextInput", field);
        olo_kit::lint::drawn(window, move |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(text.into())));
        olo_kit::lint::settle(window);
    }

    fn check_fields(window: &olo_kit::WindowHandle<PanelView>, action: &'static str, problem: Option<&str>) {
        let nodes = olo_kit::lint::nodes(window);
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr(action))).unwrap();
        assert_eq!(button.enabled, problem.is_none(), "{action}");
        if let Some(problem) = problem {
            let notes: Vec<_> = nodes.iter().filter(|n| n.role == "Label" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect();
            assert!(notes.contains(&problem), "{problem}: {notes:?}");
        }
    }

    #[test]
    fn network_validation_keeps_the_bad_dns_entry_beside_a_good_one() {
        crate::test_language::in_locale("en", "UTC", &[("OLO_NM_BUS", "")], || {
            let _lint = olo_kit::lint::Lint::new();
            for (language, problem) in [("en", "“Île'O{}” isn’t an IPv4 address."), ("de", "„Île'O{}“ ist keine IPv4-Adresse.")] {
                olo_kit::words::set(language);
                let window = network_fields("Ethernet");
                enter(&window, "DNS", "192.0.2.8");
                check_fields(&window, "Apply", None);
                olo_kit::lint::drawn(&window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(", Île'O{}".into())));
                olo_kit::lint::settle(&window);
                check_fields(&window, "Apply", Some(problem));
                window.close();
            }
        });
    }

    #[test]
    fn network_validation_explains_host_and_shaping_errors_in_german() {
        crate::test_language::in_locale("de", "UTC", &[("OLO_NM_BUS", "")], || {
            let _lint = olo_kit::lint::Lint::new();
            let window = network_fields("Hosts");
            crate::lint::click(&window, "Button", "Add");
            olo_kit::lint::drawn(&window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("192.0.2.8".into())));
            olo_kit::lint::settle(&window);
            check_fields(&window, "Save", Some("192.0.2.8 hat keinen Namen."));
            enter(&window, "Names", "München'O");
            check_fields(&window, "Save", Some("„München'O“ ist kein gültiger Hostname."));
            window.close();

            let window = network_fields("Shaping");
            enter(&window, "Received Jitter", "15");
            check_fields(&window, "Turn On", Some("Der Jitter darf die Verzögerung nicht überschreiten."));
            enter(&window, "Received Delay", "20");
            check_fields(&window, "Turn On", None);
            enter(&window, "Sent Bandwidth", "1.5");
            check_fields(&window, "Turn On", Some("Geben Sie für die Bandbreite eine ganze Zahl ein."));
            window.close();
        });
    }

    #[test]
    fn network_validation_shows_the_current_limits_in_german() {
        crate::test_language::in_locale("de", "UTC", &[("OLO_NM_BUS", "")], || {
            let _lint = olo_kit::lint::Lint::new();
            let window = network_fields("Shaping");
            window.update(|v, cx| {
                let mut shared = state_of(v).unwrap().link.shared.lock().unwrap();
                let down = shaping::Shape { loss: 2.0, ..Default::default() };
                shared.extra.shaping.push(("olo-test-no-adapter".into(), Shaping { down: Some(down), up: None }));
                cx.invalidate();
            });
            olo_kit::lint::settle(&window);
            let nodes = olo_kit::lint::nodes(&window);
            window.close();
            let labels: Vec<_> = nodes.iter().filter(|n| n.role == "Label" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect();
            assert!(labels.contains(&"Gedrosselt. Empfang: 2 % Verlust. Senden: so schnell es geht."), "{labels:?}");
        });
    }

    /// A test run with an `OLO_NM_BUS` that names no bus still has the
    /// made-up networks: it never reads this computer's, nor has its Wi-Fi
    /// scan. (Programs of their own, which only ask which they have.)
    #[test]
    fn tests_never_reach_this_computers_networks() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        for bus in [OsStr::new(""), OsStr::from_bytes(b"\xff")] {
            let ran = own_program_with("network::tests::tests_never_reach_this_computers_networks", |command| {
                command.env("OLO_NM_BUS", bus).env_remove("OLO_FAKE_NETWORKS");
            });
            if ran.is_none() {
                assert!(fake_networks());
                return;
            }
        }
    }

    /// Both interfaces have addresses. Wi-Fi can carry traffic even with
    /// Ethernet first, and NetworkManager can leave a stale primary after
    /// a route disappears.
    #[test]
    fn service_order_marks_only_a_working_primary() {
        if own_program_with("network::tests::service_order_marks_only_a_working_primary", |cmd| {
            cmd.env_remove("OLO_NM_BUS");
        })
        .is_some()
        {
            return;
        }
        let mut lint = olo_kit::lint::Lint::new();
        crate::set_for_tests(crate::lint::fresh_prefs());
        let panel = panel::Panel::Network;
        let section = panel.sections().iter().position(|s| s.page == panel::Page::Network(Page::Order)).unwrap();
        let (width, height) = panel.design();
        let options = WindowOptions::new(panel.window_title(), width, height).fits_content();
        let mut status = fake_status();
        let wifi = &mut status.devices[0];
        wifi.state = 100;
        wifi.addresses = vec!["192.0.2.2/24".into()];
        wifi.gateway = Some("192.0.2.1".into());
        let mut wired = wifi.clone();
        wired.path = "/fake/eth0".into();
        wired.interface = "eth0".into();
        wired.kind = Kind::Ethernet;
        wired.addresses = vec!["198.51.100.2/24".into()];
        status.devices.push(wired);
        for (primary, gateway, ipv6, in_use) in [(0, true, false, Some("Wi-Fi")), (1, false, false, None), (1, false, true, Some("Ethernet"))] {
            let mut snapshot = status.clone();
            snapshot.devices[1].gateway = gateway.then(|| "198.51.100.1".into());
            snapshot.primary = Some(snapshot.devices[primary].kind);
            snapshot.primary_device = Some(snapshot.devices[primary].path.clone());
            snapshot.primary_ipv6 = ipv6;
            let nodes = lint.tree_after(
                &options,
                move |cx| PanelView::new(panel, Default::default(), cx),
                move |view, cx| {
                    // Keep each snapshot independent of the Wi-Fi example worker.
                    static FIXTURE: OnceLock<Link> = OnceLock::new();
                    let link = FIXTURE.get_or_init(|| Link { shared: Default::default(), tx: channel().0 });
                    link.shared.lock().unwrap().status = Some(Ok(snapshot.clone()));
                    state_of(view).unwrap().link = link;
                    view.show_section(section, cx);
                },
            );
            let rows: Vec<_> = nodes.iter().filter(|n| n.role == "Row").filter_map(|n| n.name.as_deref()).collect();
            assert!(rows.iter().any(|r| r.contains(tr("Ethernet"))) && rows.iter().any(|r| r.contains(tr("Wi-Fi"))), "{rows:?}");
            let marked: Vec<_> = rows.iter().filter(|r| r.contains(tr("In use"))).collect();
            match in_use {
                Some(service) => assert!(marked.len() == 1 && marked[0].contains(tr(service)), "{rows:?}"),
                None => assert!(marked.is_empty(), "{rows:?}"),
            }
        }
    }

    /// What NetworkManager wouldn't do is told in the person's language.
    /// (A program of its own, on a bus that isn't there: every request
    /// fails, and none reaches this computer's NetworkManager.)
    #[test]
    fn a_refused_request_is_told_in_the_persons_language() {
        const NO_BUS: &str = "unix:path=/nonexistent/olo-test-bus";
        let ran = own_program_with("network::tests::a_refused_request_is_told_in_the_persons_language", |command| {
            command.env("OLO_NM_BUS", NO_BUS).env_remove("OLO_FAKE_NETWORKS").env("OLO_LANGUAGE", "de");
        });
        if ran.is_some() {
            return;
        }
        assert_eq!(std::env::var("OLO_NM_BUS").as_deref(), Ok(NO_BUS));
        olo_kit::words::set("de");
        let (tx, woken) = channel();
        let link = link(olo_kit::Proxy::new(move |_| {
            let _ = tx.send(());
        }));
        let path = || "/org/freedesktop/NetworkManager/Devices/1".to_owned();
        let net = || Network { ssid: "Studio".into(), strength: 80, secure: true, enterprise: false, key_mgmt: "wpa-psk", ap: "/ap/1".into(), active: false, known: false };
        for (request, said) in [
            (Request::Wireless(true), "Das WLAN konnte nicht ein- oder ausgeschaltet werden."),
            (Request::Join(path(), net(), None), "Dem Netzwerk konnte nicht beigetreten werden."),
            (Request::JoinEnterprise(path(), net(), Box::default()), "Dem Netzwerk konnte nicht beigetreten werden."),
            (Request::Disconnect(path()), "Das Netzwerk konnte nicht getrennt werden."),
            (Request::Forget("Studio".into()), "Das Netzwerk konnte nicht vergessen werden."),
            (Request::VpnUp(path()), "Das VPN konnte nicht verbunden werden."),
            (Request::Deactivate(path()), "Die Verbindung konnte nicht getrennt werden."),
            (Request::Delete(path()), "Das VPN konnte nicht entfernt werden."),
            (Request::ImportWireguard("/nonexistent/office.conf".into()), "Die Datei konnte nicht gelesen werden."),
            (Request::StartHotspot { device: path(), ssid: "Studio".into(), password: "correct horse".into() }, "Der Hotspot konnte nicht gestartet werden."),
            (Request::Connect(path()), "Die Leitung konnte nicht verbunden werden."),
            (Request::Addressing { device: path(), profile: path(), ipv4: Default::default() }, "Die Verbindung konnte nicht geändert werden."),
        ] {
            link.shared.lock().unwrap().error = None;
            link.tx.send(request).unwrap();
            let error = loop {
                woken.recv_timeout(HANG_GUARD).expect("the worker never answered");
                if let Some(error) = link.shared.lock().unwrap().error.take() {
                    break error;
                }
            };
            assert_eq!(error, said);
        }
    }
}

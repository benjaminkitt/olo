//! `nm-fake [--address ADDRESS] [--network SSID:PASSWORD]… [--enterprise
//! SSID]… [--ap SSID:STRENGTH]… [--wired]… [--wifi SSID | --wifi-adapter]…
//! [--external IFACE]… [--dump FILE]`: a stand-in NetworkManager for
//! tests, so nothing touches the real one (its saved networks and their
//! passwords, this computer's links). It takes the name
//! org.freedesktop.NetworkManager on the bus at ADDRESS (default: the
//! session bus, `DBUS_SESSION_BUS_ADDRESS`) and answers what
//! `olo_system::network` asks:
//!
//! - the saved connections (`ListConnections`, each one's `GetSettings`,
//!   `GetSecrets`, `Update`, `Update2` and `Delete`), and saving another
//!   (`AddConnection`). Each `--network` is a saved WPA one (an empty
//!   password: an open one), each `--enterprise` a WPA-Enterprise one;
//! - Each `--wired` adds a connected Ethernet adapter (enp3s0, then
//!   enp4s0), up to two. Each `--wifi SSID` adds a Wi-Fi adapter (wlan0,
//!   wlan1, …) joined to that network. `--wifi-adapter` adds an idle one.
//!   Saved Wi-Fi networks and each `--ap` are in range.
//!   Each has its addresses, router and DNS (from "DHCP", or its
//!   connection's own), Activate, Deactivate, Disconnect, Reapply and
//!   `GetAppliedConnection`. Each `--external IFACE` is a tunnel another
//!   program set up (a VPN's, such as Tailscale's), shown connected with
//!   a connection NetworkManager made up for it, its activation flagged
//!   external (`StateFlags`), as NetworkManager shows such links. The
//!   default route goes where the lowest
//!   route metric is (NetworkManager's: Ethernet 100, Wi-Fi 600, unless a
//!   connection says), as `PrimaryConnection` and its type. What changes
//!   is signalled as NetworkManager does (`StateChanged`,
//!   `PropertiesChanged`).
//!
//! `--dump FILE` is rewritten with every saved connection (as JSON: id,
//! type, ssid, key-mgmt, psk, route metric, DNS, addresses) whenever one
//! changes. Point programs at it with `OLO_NM_BUS=ADDRESS`.
//!
//! `nm-fake --address ADDRESS --tell WHAT` tells a running one, as a
//! test would the world: `wired down` (the cable out), `wired up`,
//! `wifi down`, `wifi up SSID`, `strength N` (the joined network's),
//! `portal [URL]` (the link carrying the default route is behind a
//! captive portal: its connectivity and the computer's "portal", URL the
//! page its DHCP names, option 114, if given), `portal off` (signed in),
//! `state` (prints the links, each with how many times it was
//! reapplied, the default route and the connectivity checks asked for
//! as JSON).
//!
//! For diagnostics, use a fresh private bus and a new private folder.
//! OLO_NET_ROOT=DIR nm-fake --address ADDRESS --dock [--extra-wired NAME]
//! pairs USB Ethernet with Wi-Fi. Both have routes on the same subnet.
//! Send "dock conflict", then "dock failover" to lose the dock route
//! and move traffic to Wi-Fi. "dock refuse" rejects a reconnect and
//! "dock stuck" accepts one without restoring the route. "dock accept"
//! restores ordinary activation. See dock.rs for the other cases. This mode writes only synthetic device files and events in DIR.
//!
//! Connectivity as NetworkManager's check finds it: `Connectivity`,
//! `ConnectivityCheckUri` (`--check-uri URI`, Fedora's by default) and
//! `CheckConnectivity`; each link's `Ip4Connectivity` (none while it
//! isn't connected) and its DHCP options (`Dhcp4Config`).
//!
//! Repeat `--wired` for a second Ethernet adapter. `--tell "wired missing"`
//! drops the first adapter’s default route while keeping its lease.
//! Reapply restores it. With `wired stuck` only `wired restored` brings
//! the route back. `wired local` has no router in the lease. Use the
//! interface name in place of `wired` for a specific adapter. Append
//! `-only` to `missing` or `stuck` for a RouteData signal alone, with
//! an empty list or an invalidation. `permission yes`, `permission auth`,
//! `permission no` and `permission absent` set network-control.
//! `wired ipv6` keeps Ethernet primary through IPv6 alone. `wired stale`
//! leaves it primary after the loss of its IPv4 routes.
//! `wired settings-timeout` sends Updated for the first active wired
//! profile and returns NoReply to its GetSettings calls until
//! `wired settings-ready` restores reads without a second signal.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use zvariant::{OwnedObjectPath, OwnedValue, Value};

#[path = "nm_fake/dock.rs"]
mod dock;
use dock::{Details, Dock};

type Settings = HashMap<String, HashMap<String, OwnedValue>>;

const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const CONTROL_PATH: &str = "/org/olo/NmFake";
const NM: &str = "org.freedesktop.NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
const IP6: &str = "org.freedesktop.NetworkManager.IP6Config";
const DHCP4: &str = "org.freedesktop.NetworkManager.DHCP4Config";
const DNS_PATH: &str = "/org/freedesktop/NetworkManager/DnsManager";
const DNS: &str = "org.freedesktop.NetworkManager.DnsManager";
/// NM_CONNECTIVITY_*.
const NONE: u32 = 1;
const PORTAL: u32 = 2;
const LIMITED: u32 = 3;
const FULL: u32 = 4;
const TYPE_ETHERNET: u32 = 1;
const TYPE_WIFI: u32 = 2;
const TYPE_TUN: u32 = 16;
/// NM_ACTIVATION_STATE_FLAG_*: layer 2 and IPv4 ready, and set up by
/// another program.
const LAYER2_READY: u32 = 0x4;
const IP4_READY: u32 = 0x8;
const IP6_READY: u32 = 0x10;
const EXTERNAL: u32 = 0x80;
/// NM_DEVICE_STATE_*.
const UNAVAILABLE: u32 = 20;
const DISCONNECTED: u32 = 30;
const IP_CONFIG: u32 = 70;
const ACTIVATED: u32 = 100;
/// NM_DEVICE_STATE_REASON_*.
const USER_REQUESTED: u32 = 39;
const CARRIER: u32 = 40;

fn value(v: Value<'_>) -> OwnedValue {
    v.try_to_owned().expect("a value")
}

fn opath(p: impl Into<String>) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p.into()).expect("an object path")
}

fn root() -> OwnedObjectPath {
    opath("/")
}

fn uuid(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn fail(e: impl std::fmt::Display) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(e.to_string())
}

/// A saved connection: its settings (no secrets) and its password.
#[derive(Debug)]
struct Saved {
    /// Its number in its path (they stay put as others go).
    n: usize,
    settings: Settings,
    psk: String,
}

fn text_of(s: &Settings, g: &str, k: &str) -> String {
    s.get(g).and_then(|x| x.get(k)).and_then(|v| String::try_from(v.clone()).ok()).unwrap_or_default()
}

fn flag_of(s: &Settings, g: &str, k: &str, or: bool) -> bool {
    s.get(g).and_then(|x| x.get(k)).and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(or)
}

/// `ipv4.route-metric`: -1 (or none) for the device type's.
fn metric_of(s: &Settings) -> i64 {
    s.get("ipv4").and_then(|x| x.get("route-metric")).and_then(|v| i64::try_from(v.clone()).ok()).unwrap_or(-1)
}

/// `ipv4.dns`: addresses in network order, as NetworkManager has them.
fn dns_of(s: &Settings) -> Vec<String> {
    let raw: Vec<u32> = s.get("ipv4").and_then(|x| x.get("dns")).and_then(|v| Vec::<u32>::try_from(v.clone()).ok()).unwrap_or_default();
    raw.into_iter().map(|a| std::net::Ipv4Addr::from(a.to_ne_bytes()).to_string()).collect()
}

/// `ipv4.address-data` (a manual configuration's).
fn addresses_of(s: &Settings) -> Vec<(String, u32)> {
    let Some(v) = s.get("ipv4").and_then(|x| x.get("address-data")) else { return Vec::new() };
    let Ok(list) = Vec::<HashMap<String, OwnedValue>>::try_from(v.clone()) else { return Vec::new() };
    list.into_iter()
        .filter_map(|a| {
            let address = a.get("address").and_then(|v| String::try_from(v.clone()).ok())?;
            let prefix = a.get("prefix").and_then(|v| u32::try_from(v.clone()).ok())?;
            Some((address, prefix))
        })
        .collect()
}

impl Saved {
    fn text(&self, g: &str, k: &str) -> String {
        text_of(&self.settings, g, k)
    }

    fn kind(&self) -> u32 {
        match self.text("connection", "type").as_str() {
            "802-3-ethernet" => TYPE_ETHERNET,
            "802-11-wireless" => TYPE_WIFI,
            "tun" => TYPE_TUN,
            "vlan" => 11,
            "bridge" => 13,
            "bond" => 10,
            _ => 0,
        }
    }

    /// A VPN (WireGuard, or a plugin's): up without a device of its own.
    fn is_vpn(&self) -> bool {
        matches!(self.text("connection", "type").as_str(), "wireguard" | "vpn")
    }

    /// A hotspot this computer makes.
    fn is_hotspot(&self) -> bool {
        self.text("802-11-wireless", "mode") == "ap"
    }

    fn ssid(&self) -> Option<String> {
        let raw = self.settings.get("802-11-wireless").and_then(|w| w.get("ssid")).and_then(|v| Vec::<u8>::try_from(v.clone()).ok())?;
        Some(String::from_utf8_lossy(&raw).into_owned())
    }

    fn dump(&self) -> serde_json::Value {
        let mtu = ["802-3-ethernet", "802-11-wireless"].iter().find_map(|g| self.settings.get(*g).and_then(|x| x.get("mtu")).and_then(|v| u32::try_from(v).ok())).unwrap_or(0);
        serde_json::json!({
            "id": self.text("connection", "id"),
            "type": self.text("connection", "type"),
            "ssid": self.ssid().unwrap_or_default(),
            "hidden": flag_of(&self.settings, "802-11-wireless", "hidden", false),
            "autoconnect": flag_of(&self.settings, "connection", "autoconnect", true),
            "key_mgmt": self.text("802-11-wireless-security", "key-mgmt"),
            "psk": self.psk,
            "enterprise": self.settings.contains_key("802-1x"),
            "route_metric": metric_of(&self.settings),
            "method": self.text("ipv4", "method"),
            "dns": dns_of(&self.settings),
            "ignore_auto_dns": flag_of(&self.settings, "ipv4", "ignore-auto-dns", false),
            "addresses": addresses_of(&self.settings).into_iter().map(|(a, p)| format!("{a}/{p}")).collect::<Vec<_>>(),
            "gateway": self.text("ipv4", "gateway"),
            "searches": self.settings.get("ipv4").and_then(|x| x.get("dns-search")).and_then(|v| Vec::<String>::try_from(v.clone()).ok()).unwrap_or_default(),
            "ipv6": self.text("ipv6", "method"),
            "mtu": mtu,
        })
    }
}

/// What "DHCP" gave a link.
#[derive(Debug, Clone)]
struct Lease {
    address: String,
    gateway: String,
    dns: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Route {
    #[default]
    Present,
    Missing,
    Stuck,
    Local,
    Subnet,
    Ipv6,
    Stale,
}

#[derive(Debug)]
struct Dev {
    iface: String,
    kind: u32,
    hw: String,
    state: u32,
    reason: u32,
    /// The saved connection in use (its number).
    active: Option<usize>,
    /// Its settings as applied (Reapply changes them; a saved
    /// connection's changes don't until then).
    applied: Settings,
    /// The access point joined (Wi-Fi).
    ap: Option<usize>,
    lease: Lease,
    /// The route metric its kind had by default when it was connected
    /// or reapplied (NetworkManager's configuration, as last read).
    default_metric: i64,
    /// Set up by another program (`--external`).
    external: bool,
    route: Route,
    version: u64,
    attempts: u32,
    reapplied: u32,
    /// Version, flags and whether the call preserved the applied settings.
    last_reapply: Option<(u64, u32, bool)>,
    details: Details,
}

#[derive(Debug)]
struct Ap {
    ssid: String,
    strength: u8,
    secure: bool,
}

struct Model {
    saved: Vec<Saved>,
    next: usize,
    devices: Vec<Dev>,
    /// One connected device whose driver rejects Reapply.
    refuse_reapply: Option<usize>,
    permission: String,
    aps: Vec<Ap>,
    wireless: bool,
    dump: Option<PathBuf>,
    /// Each kind's route metric by default, from Olo's conf.d file as
    /// last read (at start and `Reload`; under `OLO_NET_ROOT`).
    defaults: Vec<(u32, i64)>,
    /// The VPNs up (their saved connections' numbers).
    vpns: Vec<usize>,
    /// A link behind a captive portal (its number), and the page its
    /// DHCP names, if any.
    portal: Option<(usize, Option<String>)>,
    /// Where NetworkManager's connectivity check asks.
    check_uri: String,
    /// How many times `CheckConnectivity` was asked.
    checks: u32,
    dock_speed: u32,
    device_error: Option<zbus::fdo::Error>,
    settings_timeout: Option<usize>,
    saved_filename: Option<(usize, String)>,
    update2_calls: u64,
    applied_reads: u64,
    dock: Option<Dock>,
}

fn vpn_path(n: usize) -> String {
    format!("{NM_PATH}/ActiveConnection/vpn{n}")
}

/// The route metrics Olo's conf.d file gives each kind of link.
fn conf_defaults() -> Vec<(u32, i64)> {
    use olo_system::netconf::{NetConf, Service};
    NetConf::read().metrics().into_iter().map(|(s, m)| (if s == Service::Ethernet { TYPE_ETHERNET } else { TYPE_WIFI }, m as i64)).collect()
}

type Shared = Arc<Mutex<Model>>;

fn conn_path(n: usize) -> String {
    format!("{SETTINGS_PATH}/{n}")
}
fn dev_path(i: usize) -> String {
    format!("{NM_PATH}/Devices/{}", i + 1)
}
fn ap_path(i: usize) -> String {
    format!("{NM_PATH}/AccessPoint/{}", i + 1)
}
fn active_path(i: usize) -> String {
    format!("{NM_PATH}/ActiveConnection/{}", i + 1)
}
fn ip4_path(i: usize) -> String {
    format!("{NM_PATH}/IP4Config/{}", i + 1)
}
fn ip6_path(i: usize) -> String {
    format!("{NM_PATH}/IP6Config/{}", i + 1)
}
fn dhcp4_path(i: usize) -> String {
    format!("{NM_PATH}/DHCP4Config/{}", i + 1)
}

/// A path's number at its end ("/…/Settings/3": 3).
fn number(path: &str) -> Option<usize> {
    path.rsplit('/').next()?.parse().ok()
}

impl Model {
    fn write_dump(&self) {
        if let Some(dump) = &self.dump {
            let all: Vec<serde_json::Value> = self.saved.iter().map(Saved::dump).collect();
            let _ = std::fs::write(dump, serde_json::to_vec_pretty(&all).unwrap_or_default());
        }
    }

    fn saved(&self, n: usize) -> Option<&Saved> {
        self.saved.iter().find(|s| s.n == n)
    }

    fn add(&mut self, settings: Settings, psk: String) -> usize {
        self.next += 1;
        let n = self.next;
        self.saved.push(Saved { n, settings, psk });
        self.write_dump();
        n
    }

    fn connected(&self, i: usize) -> bool {
        !self.devices[i].details.absent && self.devices[i].state == ACTIVATED
    }

    /// The route metric a link's routes get: its connection's, else its
    /// kind's when it was applied.
    fn metric(&self, i: usize) -> i64 {
        let d = &self.devices[i];
        match metric_of(&d.applied) {
            m if m >= 0 => m,
            _ => d.default_metric,
        }
    }

    fn default_for(&self, kind: u32) -> i64 {
        self.defaults.iter().find(|(k, _)| *k == kind).map(|(_, m)| *m).unwrap_or(if kind == TYPE_ETHERNET { 100 } else { 600 })
    }

    /// Its addresses, router and DNS servers.
    fn ip(&self, i: usize) -> (Vec<(String, u32)>, String, Vec<String>) {
        let d = &self.devices[i];
        if !self.connected(i) || d.details.no_lease || text_of(&d.applied, "ipv4", "method") == "disabled" {
            return (vec![], String::new(), vec![]);
        }
        // A hotspot: NetworkManager's shared network, no router.
        if text_of(&d.applied, "802-11-wireless", "mode") == "ap" {
            return (vec![("10.42.0.1".into(), 24)], String::new(), Vec::new());
        }
        let manual = text_of(&d.applied, "ipv4", "method") == "manual";
        let (addresses, gateway) =
            if manual { (addresses_of(&d.applied), text_of(&d.applied, "ipv4", "gateway")) } else { (vec![(d.lease.address.clone(), d.details.prefix.unwrap_or(24))], d.lease.gateway.clone()) };
        let mut dns = dns_of(&d.applied);
        if !flag_of(&d.applied, "ipv4", "ignore-auto-dns", false) && !manual {
            dns.extend(d.lease.dns.iter().cloned());
        }
        let lost = d.route != Route::Present || d.details.lost_route || flag_of(&d.applied, "ipv4", "never-default", false);
        (addresses, if lost { String::new() } else { gateway }, if d.details.no_dns { vec![] } else { dns })
    }

    /// A link's connectivity, as NetworkManager's check finds it.
    fn connectivity_of(&self, i: usize) -> u32 {
        match self.portal {
            _ if !self.connected(i) => NONE,
            Some((p, _)) if p == i => PORTAL,
            _ if self.v6(i) && !self.v4(i) => NONE,
            _ if self.devices[i].details.unchecked => 0,
            _ if self.devices[i].details.limited => LIMITED,
            _ => FULL,
        }
    }

    /// The computer's: its default route's link's.
    fn connectivity(&self) -> u32 {
        match self.primary() {
            Some(i) if self.v6(i) && !self.devices[i].details.v6_limited => FULL,
            Some(i) => self.connectivity_of(i),
            None if self.devices.iter().any(|d| d.details.limited && d.state == ACTIVATED) => LIMITED,
            None => NONE,
        }
    }

    /// NetworkManager can still name a link after its IPv4 routes disappear.
    fn primary(&self) -> Option<usize> {
        if let Some(i) = (0..self.devices.len()).find(|&i| self.connected(i) && matches!(self.devices[i].route, Route::Stale | Route::Ipv6)) {
            return Some(i);
        }
        let usable = |i: usize| self.v6(i) || !self.ip(i).1.is_empty();
        if let Some(dock) = &self.dock {
            if dock.handoff && self.connected(0) {
                return None;
            }
            if let Some(i) = dock.preferred.filter(|&i| usable(i)) {
                return Some(i);
            }
        }
        (0..self.devices.len()).filter(|&i| usable(i)).min_by_key(|&i| (self.metric(i), i))
    }

    // A stale primary or a working IPv6 link can coexist with an IPv4
    // default on a different adapter.
    fn primary_ipv4(&self) -> Option<usize> {
        let primary = self.primary()?;
        if matches!(self.devices[primary].route, Route::Stale | Route::Ipv6) {
            return (0..self.devices.len()).filter(|&i| !self.ip(i).1.is_empty()).min_by_key(|&i| (self.metric(i), i));
        }
        self.v4(primary).then_some(primary)
    }

    fn activate(&mut self, n: usize, i: usize) -> zbus::fdo::Result<()> {
        let s = self.saved(n).ok_or_else(|| zbus::fdo::Error::UnknownObject(conn_path(n)))?;
        let d = self.devices.get(i).ok_or_else(|| fail("no such device"))?;
        if d.details.absent {
            return Err(fail("the adapter was removed"));
        }
        if s.kind() != d.kind {
            return Err(fail("the connection isn't for this device"));
        }
        if d.kind == TYPE_WIFI && !self.wireless {
            return Err(fail("Wi-Fi is off"));
        }
        let (settings, ssid, hotspot) = (s.settings.clone(), s.ssid(), s.is_hotspot());
        let ap = if hotspot { None } else { ssid.and_then(|ssid| self.aps.iter().position(|a| a.ssid == ssid)) };
        if self.devices[i].kind == TYPE_WIFI && ap.is_none() && !hotspot {
            return Err(fail("the network isn't in range"));
        }
        let default_metric = self.default_for(self.devices[i].kind);
        let d = &mut self.devices[i];
        if let Some(dock) = self.dock.as_mut() {
            d.details.generation = Some(dock.next_active);
            dock.next_active += 1;
        }
        (d.active, d.applied, d.ap, d.state, d.reason, d.default_metric) = (Some(n), settings, ap, ACTIVATED, 0, default_metric);
        d.version += 1;
        d.route = Route::Present;
        Ok(())
    }

    fn deactivate(&mut self, i: usize, state: u32, reason: u32) {
        let d = &mut self.devices[i];
        (d.active, d.applied, d.ap, d.state, d.reason) = (None, Settings::new(), None, state, reason);
    }

    /// What clients see, to say what changed: (path, interface, property,
    /// value).
    fn seen(&self) -> Vec<(String, &'static str, &'static str, String)> {
        let mut out = Vec::new();
        let primary = self.primary();
        let primary_ipv4 = self.primary_ipv4();
        out.push((NM_PATH.to_owned(), NM, "Devices", format!("{:?}", self.present())));
        out.push((DNS_PATH.to_owned(), DNS, "Configuration", self.dns_stamp()));
        out.push((NM_PATH.to_owned(), NM, "PrimaryConnection", format!("{primary:?}")));
        out.push((NM_PATH.to_owned(), NM, "PrimaryConnectionType", format!("{:?}", primary.map(|i| self.devices[i].kind))));
        out.push((NM_PATH.to_owned(), NM, "ActiveConnections", format!("{:?} {:?}", self.active_paths(), self.vpns)));
        out.push((NM_PATH.to_owned(), NM, "WirelessEnabled", self.wireless.to_string()));
        out.push((NM_PATH.to_owned(), NM, "Connectivity", self.connectivity().to_string()));
        for (i, d) in self.devices.iter().enumerate() {
            let p = dev_path(i);
            out.push((p.clone(), DEVICE, "State", d.state.to_string()));
            out.push((p.clone(), DEVICE, "Ip4Connectivity", self.connectivity_of(i).to_string()));
            out.push((p.clone(), DEVICE, "Dhcp4Config", self.dhcp(i).to_string()));
            out.push((p.clone(), DEVICE, "HwAddress", d.hw.clone()));
            out.push((p.clone(), DEVICE, "Udi", d.udi()));
            out.push((p.clone(), DEVICE, "Interface", d.iface.clone()));
            out.push((p.clone(), DEVICE, "DeviceType", d.kind.to_string()));
            out.push((p.clone(), DEVICE, "Ip6Config", self.v6(i).to_string()));
            out.push((p.clone(), DEVICE, "Ip6Connectivity", format!("{:?}", (self.v6(i), d.details.v6_limited))));
            let interface = if d.kind == TYPE_WIFI { WIRELESS } else { WIRED };
            if matches!(d.kind, TYPE_WIFI | TYPE_ETHERNET) {
                out.push((p.clone(), interface, "PermHwAddress", d.permanent().to_owned()));
            }
            out.push((p.clone(), DEVICE, "StateReason", d.reason.to_string()));
            out.push((p.clone(), DEVICE, "ActiveConnection", self.active(i).to_string()));
            out.push((p.clone(), DEVICE, "Ip4Config", self.config4(i).to_string()));
            out.push((p.clone(), DEVICE, "AvailableConnections", d.details.missing_applied.to_string()));
            out.push((p.clone(), DEVICE, "Managed", (!d.details.absent).to_string()));
            if d.kind == TYPE_WIFI {
                out.push((p.clone(), WIRELESS, "ActiveAccessPoint", format!("{:?}", d.ap)));
            }
            if d.kind == TYPE_ETHERNET {
                out.push((p, WIRED, "Carrier", (d.state != UNAVAILABLE).to_string()));
            }
            out.push((ip4_path(i), IP4, "AddressData", format!("{:?}", self.ip(i).0)));
            out.push((ip4_path(i), IP4, "Gateway", self.ip(i).1));
            out.push((ip4_path(i), IP4, "NameserverData", format!("{:?}", self.ip(i).2)));
            out.push((ip4_path(i), IP4, "RouteData", format!("{:?}", (self.metric(i), self.ip(i).1, d.details.table, d.route == Route::Subnet))));
            out.push((ip6_path(i), IP6, "RouteData", self.v6(i).to_string()));
            // A sign-in result alone doesn't change the DHCP options.
            let page = self.portal.as_ref().filter(|(p, _)| *p == i).and_then(|(_, url)| url.as_deref());
            let lease = (self.dhcp(i), &d.lease.address, matches!(d.route, Route::Local | Route::Ipv6), d.details.prefix, d.details.expiry, d.details.no_dns, page);
            out.push((dhcp4_path(i), DHCP4, "Options", format!("{lease:?}")));
            if self.activation_state(i) != 4 {
                out.push((self.active(i).to_string(), ACTIVE, "State", self.activation_state(i).to_string()));
                out.push((self.active(i).to_string(), ACTIVE, "Connection", format!("{:?}", d.active)));
                out.push((self.active(i).to_string(), ACTIVE, "Devices", d.details.mismatched_device.to_string()));
                out.push((self.active(i).to_string(), ACTIVE, "Default", (primary_ipv4 == Some(i)).to_string()));
                out.push((self.active(i).to_string(), ACTIVE, "Default6", (primary == Some(i) && self.v6(i)).to_string()));
            }
        }
        for (i, a) in self.aps.iter().enumerate() {
            out.push((ap_path(i), AP, "Strength", a.strength.to_string()));
        }
        out
    }

    fn state_json(&self) -> String {
        let devices: Vec<serde_json::Value> = (0..self.devices.len())
            .filter(|&i| !self.devices[i].details.absent)
            .map(|i| {
                let d = &self.devices[i];
                let (addresses, gateway, dns) = self.ip(i);
                serde_json::json!({
                    "interface": d.iface, "state": d.state, "metric": self.metric(i), "reapplied": d.reapplied,
                    "version": d.version, "attempts": d.attempts, "last_reapply": d.last_reapply.map(|(version, flags, unchanged)| serde_json::json!({"version":version,"flags":flags,"unchanged":unchanged})),
                    "activations": d.details.activations, "deactivations": d.details.deactivations,
                    "active": self.active(i).as_str(), "requested_profile": d.details.requested, "requested_device": d.details.requested_device,
                    "current_mac": d.hw, "permanent_mac": d.permanent(), "connectivity": self.connectivity_of(i),
                    "ip6_connectivity": if !self.v6(i) {0} else if d.details.v6_limited { LIMITED } else { FULL },
                    "connection": d.active.and_then(|n| self.saved(n)).map(|s| s.text("connection", "id")),
                    "addresses": addresses.iter().map(|(a, p)| format!("{a}/{p}")).collect::<Vec<_>>(), "gateway": gateway, "dns": dns,
                })
            })
            .collect();
        serde_json::json!({
            "devices": devices, "primary": self.primary().map(|i| self.devices[i].iface.clone()), "wireless": self.wireless,
            "device_error": self.device_error.is_some(), "update2_calls": self.update2_calls,
            "connectivity": self.connectivity(), "checks": self.checks, "applied_reads": self.applied_reads,
        })
        .to_string()
    }
}

/// Signal what changed since `before` (`Model::seen`), as NetworkManager
/// would: `PropertiesChanged` for each object's (the values left for the
/// asking), `StateChanged` for a device's state.
async fn announce(conn: &zbus::Connection, model: &Shared, before: Vec<(String, &'static str, &'static str, String)>) {
    let after = model.lock().unwrap().seen();
    if model.lock().unwrap().dock.is_some() {
        dock::publish(conn, model, &before, &after).await;
    }
    let mut groups: Vec<((String, &'static str), Vec<&'static str>)> = Vec::new();
    let mut states = Vec::new();
    for (path, iface, prop, now) in &after {
        let was = before.iter().find(|(p, i, n, _)| p == path && i == iface && n == prop).map(|x| &x.3);
        if was == Some(now) {
            continue;
        }
        if *iface == DEVICE && *prop == "State" {
            states.push((path.clone(), now.parse::<u32>().unwrap_or(0), was.and_then(|w| w.parse::<u32>().ok()).unwrap_or(0)));
        }
        match groups.iter_mut().find(|(k, _)| k.0 == *path && k.1 == *iface) {
            Some((_, props)) => props.push(prop),
            None => groups.push(((path.clone(), iface), vec![prop])),
        }
    }
    for ((path, iface), props) in groups {
        // An access point's strength with its value, as NetworkManager
        // sends them all (clients take it from there); the rest only
        // named.
        let mut changed: HashMap<&str, Value> = HashMap::new();
        let mut named = Vec::new();
        for prop in props {
            let now = after.iter().find(|(p, i, n, _)| *p == path && *i == iface && *n == prop).and_then(|x| x.3.parse::<u8>().ok());
            match now {
                Some(v) if iface == AP && prop == "Strength" => _ = changed.insert(prop, Value::from(v)),
                _ => named.push(prop),
            }
        }
        let _ = conn.emit_signal(None::<zbus::names::BusName>, path.as_str(), "org.freedesktop.DBus.Properties", "PropertiesChanged", &(iface, changed, named)).await;
    }
    for (path, new, old) in states {
        let reason = number(&path).and_then(|i| model.lock().unwrap().devices.get(i - 1).map(|d| d.reason)).unwrap_or(0);
        let _ = conn.emit_signal(None::<zbus::names::BusName>, path.as_str(), DEVICE, "StateChanged", &(new, old, reason)).await;
    }
}

// ---- NetworkManager ----------------------------------------------------------

struct Nm {
    model: Shared,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Nm {
    #[zbus(property)]
    fn devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        let model = self.model.lock().unwrap();
        if model.device_error.is_some() {
            // Older managers provide only GetDevices. Omit Devices from GetAll.
            return Err(zbus::fdo::Error::UnknownProperty("Devices".into()));
        }
        Ok(model.present())
    }

    #[zbus(property)]
    fn all_devices(&self) -> Vec<OwnedObjectPath> {
        self.model.lock().unwrap().present()
    }

    fn get_permissions(&self) -> HashMap<String, String> {
        let permission = self.model.lock().unwrap().permission.clone();
        if permission == "absent" { HashMap::new() } else { HashMap::from([("org.freedesktop.NetworkManager.network-control".into(), permission)]) }
    }

    fn get_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        let mut model = self.model.lock().unwrap();
        if let Some(e) = model.device_error.take() {
            return Err(e);
        }
        Ok(model.present())
    }

    fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
        self.all_devices()
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        let m = self.model.lock().unwrap();
        let mut out = m.active_paths();
        out.extend(m.vpns.iter().map(|n| opath(vpn_path(*n))));
        out
    }

    #[zbus(property)]
    fn primary_connection(&self) -> OwnedObjectPath {
        let m = self.model.lock().unwrap();
        m.primary().map(|i| m.active(i)).unwrap_or_else(root)
    }

    #[zbus(property)]
    fn primary_connection_type(&self) -> String {
        let m = self.model.lock().unwrap();
        match m.primary().map(|i| m.devices[i].kind) {
            Some(TYPE_ETHERNET) => "802-3-ethernet".into(),
            Some(TYPE_WIFI) => "802-11-wireless".into(),
            _ => String::new(),
        }
    }

    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        self.model.lock().unwrap().wireless
    }

    #[zbus(property)]
    async fn set_wireless_enabled(&mut self, on: bool, #[zbus(connection)] conn: &zbus::Connection) {
        let before = {
            let mut m = self.model.lock().unwrap();
            let before = m.seen();
            m.wireless = on;
            if !on {
                for i in 0..m.devices.len() {
                    if m.devices[i].kind == TYPE_WIFI {
                        m.deactivate(i, UNAVAILABLE, 0);
                    }
                }
            }
            before
        };
        announce(conn, &self.model, before).await;
    }

    #[zbus(property)]
    fn wireless_hardware_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn networking_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn version(&self) -> String {
        "1.52.0-olo-fake".into()
    }

    /// The computer's connectivity, as the check found it (NM_CONNECTIVITY_*).
    #[zbus(property)]
    fn connectivity(&self) -> u32 {
        self.model.lock().unwrap().connectivity()
    }

    #[zbus(property)]
    fn connectivity_check_uri(&self) -> String {
        self.model.lock().unwrap().check_uri.clone()
    }

    #[zbus(property)]
    fn connectivity_check_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn connectivity_check_available(&self) -> bool {
        true
    }

    /// The check made again now: what it finds.
    fn check_connectivity(&self) -> u32 {
        let mut m = self.model.lock().unwrap();
        m.checks += 1;
        m.connectivity()
    }

    /// NM_STATE_CONNECTED_GLOBAL, or DISCONNECTED.
    #[zbus(property)]
    fn state(&self) -> u32 {
        let m = self.model.lock().unwrap();
        if m.primary().is_some() {
            70
        } else if (0..m.devices.len()).any(|i| m.connected(i)) {
            50
        } else {
            20
        }
    }

    /// Its configuration read again: what links get by default when next
    /// connected or reapplied.
    fn reload(&self, _flags: u32) {
        self.model.lock().unwrap().defaults = conf_defaults();
    }

    async fn activate_connection(
        &self,
        connection: OwnedObjectPath,
        device: OwnedObjectPath,
        _specific: OwnedObjectPath,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let n = number(connection.as_str()).ok_or_else(|| fail("no connection"))?;
        // A VPN: up over whatever carries the traffic.
        let vpn = self.model.lock().unwrap().saved(n).is_some_and(Saved::is_vpn);
        if vpn {
            let before = {
                let mut m = self.model.lock().unwrap();
                let before = m.seen();
                if !m.vpns.contains(&n) {
                    m.vpns.push(n);
                }
                before
            };
            let _ = server.at(vpn_path(n).as_str(), VpnActiveObj { model: self.model.clone(), n }).await;
            announce(conn, &self.model, before).await;
            return Ok(opath(vpn_path(n)));
        }
        let before = {
            let mut m = self.model.lock().unwrap();
            let i = match number(device.as_str()) {
                Some(d) if d > 0 && device.as_str().starts_with(&format!("{NM_PATH}/Devices/")) => d - 1,
                // "/": the first device it fits.
                _ => {
                    let kind = m.saved(n).map(Saved::kind).unwrap_or(0);
                    m.devices.iter().position(|d| !d.details.absent && d.kind == kind).ok_or_else(|| fail("no device for it"))?
                }
            };
            let before = m.seen();
            let d = m.devices.get_mut(i).ok_or_else(|| fail("no such device"))?;
            d.details.activations += 1;
            d.details.requested = Some(connection.to_string());
            d.details.requested_device = Some(device.to_string());
            if d.details.refuse {
                return Err(fail("the adapter refused activation"));
            }
            m.activate(n, i)?;
            m.renewed(i)?;
            (before, m.active(i), m.devices[i].details.lost_reply)
        };
        announce(conn, &self.model, before.0).await;
        if before.2 {
            return Err(zbus::fdo::Error::NoReply("Activation reply timed out".into()));
        }
        Ok(before.1)
    }

    async fn add_and_activate_connection(
        &self,
        mut settings: Settings,
        device: OwnedObjectPath,
        specific: OwnedObjectPath,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(OwnedObjectPath, OwnedObjectPath)> {
        let i = number(device.as_str()).map(|d| d - 1).ok_or_else(|| fail("no device"))?;
        let (n, before) = {
            let mut m = self.model.lock().unwrap();
            let d = m.devices.get(i).ok_or_else(|| fail("no such device"))?;
            let kind = d.kind;
            // Filled in from the access point, as NetworkManager does.
            let ssid = number(specific.as_str()).and_then(|a| m.aps.get(a - 1)).map(|a| a.ssid.clone());
            let id = ssid.clone().unwrap_or_else(|| "Wired connection".into());
            let next = m.next + 1;
            let c = settings.entry("connection".into()).or_default();
            c.entry("id".into()).or_insert_with(|| value(Value::from(id.as_str())));
            c.entry("uuid".into()).or_insert_with(|| value(Value::from(uuid(next))));
            c.entry("type".into()).or_insert_with(|| value(Value::from(if kind == TYPE_WIFI { "802-11-wireless" } else { "802-3-ethernet" })));
            if let Some(ssid) = ssid {
                settings.entry("802-11-wireless".into()).or_default().entry("ssid".into()).or_insert_with(|| value(Value::from(ssid.as_bytes().to_vec())));
            }
            let psk = settings.get_mut("802-11-wireless-security").and_then(|s| s.remove("psk")).and_then(|v| String::try_from(v).ok()).unwrap_or_default();
            let n = m.add(settings, psk);
            let before = m.seen();
            m.activate(n, i)?;
            (n, before)
        };
        server.at(conn_path(n).as_str(), Connection { model: self.model.clone(), n }).await?;
        announce(conn, &self.model, before).await;
        Ok((opath(conn_path(n)), self.model.lock().unwrap().active(i)))
    }

    async fn deactivate_connection(&self, active: OwnedObjectPath, #[zbus(connection)] conn: &zbus::Connection, #[zbus(object_server)] server: &zbus::ObjectServer) -> zbus::fdo::Result<()> {
        if let Some(n) = active.as_str().rsplit('/').next().and_then(|l| l.strip_prefix("vpn")).and_then(|n| n.parse::<usize>().ok()) {
            let before = {
                let mut m = self.model.lock().unwrap();
                if !m.vpns.contains(&n) {
                    return Err(fail("not active"));
                }
                let before = m.seen();
                m.vpns.retain(|x| *x != n);
                before
            };
            let _ = server.remove::<VpnActiveObj, _>(vpn_path(n).as_str()).await;
            announce(conn, &self.model, before).await;
            return Ok(());
        }
        let before = {
            let mut m = self.model.lock().unwrap();
            let i = (0..m.devices.len()).find(|i| m.connected(*i) && m.active(*i) == active).ok_or_else(|| fail("not active"))?;
            m.devices[i].details.deactivations += 1;
            let before = m.seen();
            m.deactivate(i, DISCONNECTED, USER_REQUESTED);
            before
        };
        announce(conn, &self.model, before).await;
        Ok(())
    }
}

// ---- Devices -------------------------------------------------------------------

struct DeviceObj {
    model: Shared,
    i: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl DeviceObj {
    #[zbus(property)]
    fn udi(&self) -> String {
        self.model.lock().unwrap().devices[self.i].udi()
    }

    #[zbus(property)]
    fn driver(&self) -> String {
        self.model.lock().unwrap().devices[self.i].driver().to_owned()
    }

    #[zbus(property)]
    fn capabilities(&self) -> u32 {
        if self.model.lock().unwrap().devices[self.i].virtual_device() { 5 } else { 1 }
    }

    #[zbus(property)]
    fn device_type(&self) -> u32 {
        self.model.lock().unwrap().devices[self.i].kind
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        self.model.lock().unwrap().devices[self.i].state
    }

    #[zbus(property)]
    fn state_reason(&self) -> (u32, u32) {
        let m = self.model.lock().unwrap();
        (m.devices[self.i].state, m.devices[self.i].reason)
    }

    #[zbus(property)]
    fn interface(&self) -> String {
        self.model.lock().unwrap().devices[self.i].iface.clone()
    }

    #[zbus(property)]
    fn ip_interface(&self) -> String {
        self.interface()
    }

    #[zbus(property)]
    fn hw_address(&self) -> String {
        self.model.lock().unwrap().devices[self.i].hw.clone()
    }

    #[zbus(property)]
    fn managed(&self) -> bool {
        !self.model.lock().unwrap().devices[self.i].details.absent
    }

    #[zbus(property)]
    fn active_connection(&self) -> OwnedObjectPath {
        self.model.lock().unwrap().active(self.i)
    }

    #[zbus(property)]
    fn ip4_config(&self) -> OwnedObjectPath {
        self.model.lock().unwrap().config4(self.i)
    }

    #[zbus(property)]
    fn ip6_config(&self) -> OwnedObjectPath {
        if self.model.lock().unwrap().v6(self.i) { opath(ip6_path(self.i)) } else { root() }
    }

    #[zbus(property)]
    fn ip4_connectivity(&self) -> u32 {
        self.model.lock().unwrap().connectivity_of(self.i)
    }

    #[zbus(property)]
    fn ip6_connectivity(&self) -> u32 {
        let m = self.model.lock().unwrap();
        if !m.v6(self.i) {
            0
        } else if m.devices[self.i].details.v6_limited {
            LIMITED
        } else {
            FULL
        }
    }

    #[zbus(property)]
    fn dhcp4_config(&self) -> OwnedObjectPath {
        if self.model.lock().unwrap().dhcp(self.i) { opath(dhcp4_path(self.i)) } else { root() }
    }

    #[zbus(property)]
    fn dhcp6_config(&self) -> OwnedObjectPath {
        root()
    }

    /// The saved connections it could use.
    #[zbus(property)]
    fn available_connections(&self) -> Vec<OwnedObjectPath> {
        let m = self.model.lock().unwrap();
        let kind = m.devices[self.i].kind;
        m.saved.iter().filter(|s| s.kind() == kind).map(|s| opath(conn_path(s.n))).collect()
    }

    async fn disconnect(&self, #[zbus(connection)] conn: &zbus::Connection) -> zbus::fdo::Result<()> {
        let before = {
            let mut m = self.model.lock().unwrap();
            if m.devices[self.i].active.is_none() {
                return Err(fail("not active"));
            }
            let before = m.seen();
            m.devices[self.i].details.deactivations += 1;
            m.deactivate(self.i, DISCONNECTED, USER_REQUESTED);
            before
        };
        announce(conn, &self.model, before).await;
        Ok(())
    }

    /// The connection's settings again (empty: its saved ones as they are
    /// now), without disconnecting.
    async fn reapply(&self, connection: Settings, version_id: u64, flags: u32, #[zbus(connection)] conn: &zbus::Connection) -> zbus::fdo::Result<()> {
        let before = {
            let mut m = self.model.lock().unwrap();
            let d = &mut m.devices[self.i];
            d.attempts += 1;
            let unchanged = connection == d.applied;
            d.last_reapply = Some((version_id, flags, unchanged));
            if version_id != 0 && version_id != d.version {
                return Err(fail("the applied connection changed"));
            }
            if m.permission == "no" {
                return Err(zbus::fdo::Error::AccessDenied("network control denied".into()));
            }
            if m.refuse_reapply == Some(self.i) {
                return Err(fail("the device refused Reapply"));
            }
            let Some(n) = m.devices[self.i].active else { return Err(fail("not active")) };
            let settings = if connection.is_empty() { m.saved(n).map(|s| s.settings.clone()).unwrap_or_default() } else { connection };
            let before = m.seen();
            let default_metric = m.default_for(m.devices[self.i].kind);
            let d = &mut m.devices[self.i];
            if settings != d.applied {
                d.version += 1;
            }
            d.applied = settings;
            d.default_metric = default_metric;
            d.reapplied += 1;
            if matches!(d.route, Route::Missing | Route::Stale) {
                d.route = Route::Present;
            }
            // A repair keeps the same activation and lease. Doctor's
            // reconnect has its own activation and renewal counters.
            if d.details.lost_route && !d.details.stuck && version_id != 0 && flags == 1 && unchanged {
                d.details.lost_route = false;
                d.details.limited = false;
            }
            before
        };
        announce(conn, &self.model, before).await;
        Ok(())
    }

    async fn get_applied_connection(&self, _flags: u32, #[zbus(connection)] conn: &zbus::Connection) -> zbus::fdo::Result<(Settings, u64)> {
        let (settings, version, negotiated) = {
            let mut m = self.model.lock().unwrap();
            m.applied_reads += 1;
            if m.devices[self.i].details.missing_applied {
                return Err(fail("applied settings are unavailable"));
            }
            if m.devices[self.i].active.is_none() {
                return Err(fail("not active"));
            }
            // A newly attached dock can report its speed after its
            // properties have been read but before the snapshot returns.
            let negotiated = self.i == 0 && m.dock_speed == 0;
            if negotiated {
                m.dock_speed = 2500;
            }
            (m.devices[self.i].applied.clone(), m.devices[self.i].version, negotiated)
        };
        if negotiated {
            let changed = HashMap::from([("Speed", Value::from(2500u32))]);
            conn.emit_signal(None::<zbus::names::BusName>, dev_path(self.i).as_str(), "org.freedesktop.DBus.Properties", "PropertiesChanged", &(WIRED, changed, Vec::<&str>::new()))
                .await
                .map_err(fail)?;
        }
        Ok((settings, version))
    }
}

struct WiredObj {
    model: Shared,
    i: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wired")]
impl WiredObj {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        self.model.lock().unwrap().devices[self.i].hw.clone()
    }

    #[zbus(property)]
    fn perm_hw_address(&self) -> String {
        self.model.lock().unwrap().devices[self.i].permanent().to_owned()
    }

    #[zbus(property)]
    fn speed(&self) -> u32 {
        let m = self.model.lock().unwrap();
        if m.devices[self.i].state == UNAVAILABLE {
            0
        } else if self.i == 0 {
            m.dock_speed
        } else {
            1000
        }
    }

    #[zbus(property)]
    fn carrier(&self) -> bool {
        self.model.lock().unwrap().devices[self.i].state != UNAVAILABLE
    }
}

struct WirelessObj {
    model: Shared,
    i: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl WirelessObj {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        self.model.lock().unwrap().devices[self.i].hw.clone()
    }

    #[zbus(property)]
    fn perm_hw_address(&self) -> String {
        self.model.lock().unwrap().devices[self.i].permanent().to_owned()
    }

    /// Kb/s.
    #[zbus(property)]
    fn bitrate(&self) -> u32 {
        if self.model.lock().unwrap().connected(self.i) { 866_000 } else { 0 }
    }

    #[zbus(property)]
    fn active_access_point(&self) -> OwnedObjectPath {
        self.model.lock().unwrap().devices[self.i].ap.map(|a| opath(ap_path(a))).unwrap_or_else(root)
    }

    #[zbus(property)]
    fn access_points(&self) -> Vec<OwnedObjectPath> {
        self.get_all_access_points()
    }

    fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
        let m = self.model.lock().unwrap();
        if !m.wireless {
            return Vec::new();
        }
        (0..m.aps.len()).map(|a| opath(ap_path(a))).collect()
    }

    fn get_access_points(&self) -> Vec<OwnedObjectPath> {
        self.get_all_access_points()
    }

    fn request_scan(&self, _options: HashMap<String, OwnedValue>) {}
}

struct ApObj {
    model: Shared,
    i: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl ApObj {
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.model.lock().unwrap().aps[self.i].ssid.as_bytes().to_vec()
    }

    #[zbus(property)]
    fn strength(&self) -> u8 {
        self.model.lock().unwrap().aps[self.i].strength
    }

    #[zbus(property)]
    fn flags(&self) -> u32 {
        u32::from(self.model.lock().unwrap().aps[self.i].secure)
    }

    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        0
    }

    /// PSK with CCMP, when secured.
    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        if self.model.lock().unwrap().aps[self.i].secure { 0x188 } else { 0 }
    }

    #[zbus(property)]
    fn frequency(&self) -> u32 {
        5180
    }
}

struct ActiveObj {
    model: Shared,
    i: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl ActiveObj {
    #[zbus(property)]
    fn id(&self) -> String {
        let m = self.model.lock().unwrap();
        m.devices[self.i].active.and_then(|n| m.saved(n)).map(|s| s.text("connection", "id")).unwrap_or_default()
    }

    #[zbus(property)]
    fn uuid(&self) -> String {
        let m = self.model.lock().unwrap();
        m.devices[self.i].active.and_then(|n| m.saved(n)).map(|s| s.text("connection", "uuid")).unwrap_or_default()
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        text_of(&self.model.lock().unwrap().devices[self.i].applied, "connection", "type")
    }

    #[zbus(property)]
    fn vpn(&self) -> bool {
        self.kind() == "vpn"
    }

    #[zbus(property)]
    fn connection(&self) -> OwnedObjectPath {
        self.model.lock().unwrap().devices[self.i].active.map(|n| opath(conn_path(n))).unwrap_or_else(root)
    }

    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        let i = if self.model.lock().unwrap().devices[self.i].details.mismatched_device { 1 } else { self.i };
        vec![opath(dev_path(i))]
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        self.model.lock().unwrap().activation_state(self.i)
    }

    #[zbus(property)]
    fn default(&self) -> bool {
        self.model.lock().unwrap().primary_ipv4() == Some(self.i)
    }

    #[zbus(property)]
    fn ip6_config(&self) -> OwnedObjectPath {
        if self.model.lock().unwrap().v6(self.i) { opath(ip6_path(self.i)) } else { root() }
    }

    #[zbus(property)]
    fn default6(&self) -> bool {
        let m = self.model.lock().unwrap();
        m.primary() == Some(self.i) && m.v6(self.i)
    }

    #[zbus(property)]
    fn controller(&self) -> OwnedObjectPath {
        let m = self.model.lock().unwrap();
        m.devices[self.i].details.controller.map(|i| opath(dev_path(i))).unwrap_or_else(root)
    }

    #[zbus(property)]
    fn master(&self) -> OwnedObjectPath {
        self.controller()
    }

    #[zbus(property)]
    fn state_flags(&self) -> u32 {
        let m = self.model.lock().unwrap();
        let mut ready = if m.connected(self.i) { LAYER2_READY } else { 0 };
        if m.v4(self.i) {
            ready |= IP4_READY;
        }
        if m.v6(self.i) {
            ready |= IP6_READY;
        }
        if m.devices[self.i].external { ready | EXTERNAL } else { ready }
    }
}

/// A VPN up.
struct VpnActiveObj {
    model: Shared,
    n: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl VpnActiveObj {
    #[zbus(property)]
    fn uuid(&self) -> String {
        self.model.lock().unwrap().saved(self.n).map(|s| s.text("connection", "uuid")).unwrap_or_default()
    }

    #[zbus(property)]
    fn default(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn default6(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn state_flags(&self) -> u32 {
        IP4_READY
    }

    #[zbus(property)]
    fn controller(&self) -> OwnedObjectPath {
        root()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.model.lock().unwrap().saved(self.n).map(|s| s.text("connection", "id")).unwrap_or_default()
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        self.model.lock().unwrap().saved(self.n).map(|s| s.text("connection", "type")).unwrap_or_default()
    }

    #[zbus(property)]
    fn connection(&self) -> OwnedObjectPath {
        opath(conn_path(self.n))
    }

    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        2
    }

    #[zbus(property)]
    fn vpn(&self) -> bool {
        true
    }
}

struct Ip4Obj {
    model: Shared,
    i: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.IP4Config")]
impl Ip4Obj {
    #[zbus(property)]
    fn route_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        let m = self.model.lock().unwrap();
        let d = &m.devices[self.i];
        if d.route == Route::Subnet {
            let ip = d.lease.address.parse::<std::net::Ipv4Addr>().unwrap();
            let subnet = std::net::Ipv4Addr::from(u32::from(ip) & !255);
            return vec![HashMap::from([("dest".into(), value(Value::from(subnet.to_string()))), ("prefix".into(), 24u32.into())])];
        }
        let gateway = m.ip(self.i).1;
        if gateway.is_empty() {
            return Vec::new();
        }
        vec![dock::default_route("0.0.0.0", &gateway, m.metric(self.i) as u32, d.details.table)]
    }

    #[zbus(property)]
    fn domains(&self) -> Vec<String> {
        self.model.lock().unwrap().domains(self.i)
    }

    #[zbus(property)]
    fn searches(&self) -> Vec<String> {
        self.domains()
    }

    #[zbus(property)]
    fn address_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        let (addresses, ..) = self.model.lock().unwrap().ip(self.i);
        addresses.into_iter().map(|(a, p)| HashMap::from([("address".to_owned(), value(Value::from(a))), ("prefix".to_owned(), value(Value::from(p)))])).collect()
    }

    #[zbus(property)]
    fn gateway(&self) -> String {
        self.model.lock().unwrap().ip(self.i).1
    }

    #[zbus(property)]
    fn nameserver_data(&self) -> Vec<HashMap<String, OwnedValue>> {
        let (.., dns) = self.model.lock().unwrap().ip(self.i);
        dns.into_iter().map(|a| HashMap::from([("address".to_owned(), value(Value::from(a)))])).collect()
    }
}

// ---- Settings ------------------------------------------------------------------

struct SettingsObj {
    model: Shared,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
impl SettingsObj {
    fn list_connections(&self) -> Vec<OwnedObjectPath> {
        self.model.lock().unwrap().saved.iter().map(|s| opath(conn_path(s.n))).collect()
    }

    #[zbus(property)]
    fn connections(&self) -> Vec<OwnedObjectPath> {
        self.list_connections()
    }

    #[zbus(property)]
    fn can_modify(&self) -> bool {
        true
    }

    async fn add_connection(&self, mut settings: Settings, #[zbus(object_server)] server: &zbus::ObjectServer) -> zbus::fdo::Result<OwnedObjectPath> {
        let kind = text_of(&settings, "connection", "type");
        if !matches!(kind.as_str(), "802-11-wireless" | "802-3-ethernet" | "wireguard" | "vpn") || text_of(&settings, "connection", "uuid").len() != 36 {
            return Err(zbus::fdo::Error::InvalidArgs("not a Wi-Fi, Ethernet or VPN connection with a uuid".into()));
        }
        if kind == "802-11-wireless" && !settings.get("802-11-wireless").is_some_and(|w| w.contains_key("ssid")) {
            return Err(zbus::fdo::Error::InvalidArgs("no ssid".into()));
        }
        let psk = settings.get_mut("802-11-wireless-security").and_then(|s| s.remove("psk")).and_then(|v| String::try_from(v).ok()).unwrap_or_default();
        let n = self.model.lock().unwrap().add(settings, psk);
        server.at(conn_path(n).as_str(), Connection { model: self.model.clone(), n }).await?;
        Ok(opath(conn_path(n)))
    }
}

struct Connection {
    model: Shared,
    n: usize,
}

impl Connection {
    fn replace(&self, mut settings: Settings) -> zbus::fdo::Result<()> {
        let mut m = self.model.lock().unwrap();
        let psk = settings.get_mut("802-11-wireless-security").and_then(|s| s.remove("psk")).and_then(|v| String::try_from(v).ok());
        let s = m.saved.iter_mut().find(|s| s.n == self.n).ok_or_else(|| zbus::fdo::Error::UnknownObject(conn_path(self.n)))?;
        // (Secrets not given are kept, as NetworkManager keeps them.)
        if let Some(psk) = psk {
            s.psk = psk;
        }
        s.settings = settings;
        m.write_dump();
        Ok(())
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl Connection {
    #[zbus(property)]
    fn filename(&self) -> String {
        self.model.lock().unwrap().saved_filename.as_ref().filter(|(n, _)| *n == self.n).map(|(_, name)| name.clone()).unwrap_or_default()
    }

    #[zbus(property)]
    fn unsaved(&self) -> bool {
        false
    }

    fn get_settings(&self) -> zbus::fdo::Result<Settings> {
        let m = self.model.lock().unwrap();
        if m.settings_timeout == Some(self.n) {
            return Err(zbus::fdo::Error::NoReply("GetSettings timed out".into()));
        }
        m.saved(self.n).map(|s| s.settings.clone()).ok_or_else(|| zbus::fdo::Error::UnknownObject(conn_path(self.n)))
    }

    fn get_secrets(&self, setting: String) -> zbus::fdo::Result<Settings> {
        let m = self.model.lock().unwrap();
        let s = m.saved(self.n).ok_or_else(|| zbus::fdo::Error::UnknownObject(conn_path(self.n)))?;
        let mut out = HashMap::new();
        if setting == "802-11-wireless-security" && !s.psk.is_empty() {
            out.insert(setting, HashMap::from([("psk".into(), value(Value::from(s.psk.as_str())))]));
        }
        Ok(out)
    }

    fn update(&self, properties: Settings) -> zbus::fdo::Result<()> {
        self.replace(properties)
    }

    fn update2(&self, settings: Settings, _flags: u32, _args: HashMap<String, OwnedValue>) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        self.model.lock().unwrap().update2_calls += 1;
        if !settings.is_empty() {
            self.replace(settings)?;
        }
        Ok(HashMap::new())
    }

    async fn delete(&self, #[zbus(object_server)] server: &zbus::ObjectServer, #[zbus(connection)] conn: &zbus::Connection) -> zbus::fdo::Result<()> {
        let before = {
            let mut m = self.model.lock().unwrap();
            let before = m.seen();
            m.saved.retain(|s| s.n != self.n);
            m.vpns.retain(|x| *x != self.n);
            for i in 0..m.devices.len() {
                if m.devices[i].active == Some(self.n) {
                    m.deactivate(i, DISCONNECTED, 0);
                }
            }
            m.write_dump();
            before
        };
        announce(conn, &self.model, before).await;
        server.remove::<Connection, _>(conn_path(self.n).as_str()).await?;
        Ok(())
    }
}

// ---- A test's say ------------------------------------------------------------

/// What a link's DHCP gave, as NetworkManager's options name it: its
/// address, and the captive portal's page (option 114, RFC 8910) if the
/// network names one.
struct Dhcp4Obj {
    model: Shared,
    i: usize,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.DHCP4Config")]
impl Dhcp4Obj {
    #[zbus(property)]
    fn options(&self) -> HashMap<String, OwnedValue> {
        let m = self.model.lock().unwrap();
        let d = &m.devices[self.i];
        let mut out = HashMap::from([("ip_address".to_owned(), value(Value::from(d.lease.address.as_str())))]);
        if let Some(expiry) = d.details.expiry {
            let prefix = d.details.prefix.unwrap_or(24);
            let mask = std::net::Ipv4Addr::from(u32::MAX << (32 - prefix));
            out.insert("subnet_mask".into(), value(Value::from(mask.to_string())));
            out.insert("expiry".into(), value(Value::from(expiry.to_string())));
            if !matches!(d.route, Route::Local | Route::Ipv6) && !d.lease.gateway.is_empty() {
                out.insert("routers".into(), value(Value::from(d.lease.gateway.as_str())));
            }
            if m.dock.is_some() {
                out.insert("dhcp_lease_time".into(), value(Value::from("3600")));
                if !d.details.no_dns {
                    out.insert("domain_name_servers".into(), value(Value::from(d.lease.dns.join(" "))));
                }
            }
        }
        if let Some((p, Some(url))) = &m.portal
            && *p == self.i
        {
            out.insert("captive_portal".into(), value(Value::from(url.as_str())));
        }
        out
    }
}

struct Control {
    model: Shared,
}

#[zbus::interface(name = "org.olo.NmFake")]
impl Control {
    async fn tell(&self, what: String, #[zbus(connection)] conn: &zbus::Connection, #[zbus(object_server)] server: &zbus::ObjectServer) -> zbus::fdo::Result<String> {
        if what == "dock counters" {
            if self.model.lock().unwrap().dock.is_none() {
                return Err(fail("start nm-fake with --dock"));
            }
            let stats = "org.freedesktop.NetworkManager.Device.Statistics";
            let counters = HashMap::from([("TxBytes", Value::from(4096u64)), ("RxBytes", Value::from(8192u64))]);
            conn.emit_signal(None::<zbus::names::BusName>, dev_path(0).as_str(), "org.freedesktop.DBus.Properties", "PropertiesChanged", &(stats, counters, Vec::<&str>::new())).await.map_err(fail)?;
            return Ok(self.model.lock().unwrap().state_json());
        }
        if what == "wired settings-ready" {
            let mut m = self.model.lock().unwrap();
            m.settings_timeout = None;
            return Ok(m.state_json());
        }
        if what == "wired settings-timeout" {
            let path = {
                let mut m = self.model.lock().unwrap();
                let n = m.devices.iter().filter(|d| d.kind == TYPE_ETHERNET).find_map(|d| d.active).ok_or_else(|| fail("no active wired profile"))?;
                m.settings_timeout = Some(n);
                conn_path(n)
            };
            conn.emit_signal(None::<zbus::names::BusName>, path.as_str(), "org.freedesktop.NetworkManager.Settings.Connection", "Updated", &()).await.map_err(fail)?;
            return Ok(self.model.lock().unwrap().state_json());
        }
        let words: Vec<&str> = what.split_whitespace().collect();
        if let ["dock", error @ ("no-reply" | "denied")] = words.as_slice() {
            {
                let mut m = self.model.lock().unwrap();
                m.change_dock("prefer-wifi")?;
                m.device_error = Some(if *error == "no-reply" { zbus::fdo::Error::NoReply("GetDevices timed out".into()) } else { zbus::fdo::Error::AccessDenied("GetDevices refused".into()) });
            }
            // Exactly one change. The same owner will answer the next read
            // without sending a second signal to rescue a stale display.
            let changed = HashMap::<&str, Value>::new();
            conn.emit_signal(None::<zbus::names::BusName>, NM_PATH, "org.freedesktop.DBus.Properties", "PropertiesChanged", &(NM, changed, vec!["PrimaryConnection"])).await.map_err(fail)?;
            return Ok(self.model.lock().unwrap().state_json());
        }
        // The device still advertises a path while its IPv4 object goes away.
        if let [iface, mode @ ("retire-ip4" | "restore-ip4")] = words.as_slice() {
            let i = self.model.lock().unwrap().devices.iter().position(|d| d.iface == *iface).ok_or_else(|| fail("no such interface"))?;
            if *mode == "retire-ip4" {
                server.remove::<Ip4Obj, _>(ip4_path(i).as_str()).await?;
            } else {
                server.at(ip4_path(i).as_str(), Ip4Obj { model: self.model.clone(), i }).await?;
            }
            return Ok(self.model.lock().unwrap().state_json());
        }
        let mut only = None;
        let mut removed = None;
        let mut permissions_changed = false;
        let before = {
            let mut m = self.model.lock().unwrap();
            if words.first() == Some(&"state") {
                return Ok(m.state_json());
            }
            let before = m.seen();
            let kind = |w: &str| if w == "wired" { TYPE_ETHERNET } else { TYPE_WIFI };
            match words.as_slice() {
                ["wired", "filename", name] => {
                    let n = m.devices.iter().filter(|d| d.kind == TYPE_ETHERNET).find_map(|d| d.active).ok_or_else(|| fail("no active wired profile"))?;
                    m.saved_filename = Some((n, (*name).to_owned()));
                }
                ["dock", "negotiating"] => {
                    m.change_dock("replug")?;
                    m.dock_speed = 0;
                }
                ["dock", case] => m.change_dock(case)?,
                ["permission", p @ ("yes" | "auth" | "no" | "absent")] => {
                    permissions_changed = m.permission != *p;
                    m.permission = (*p).into();
                }
                [link, mode @ ("missing" | "missing-only" | "stuck" | "stuck-only" | "restored" | "local" | "subnet" | "ipv6" | "stale")] => {
                    let i = m.devices.iter().position(|d| d.kind == TYPE_ETHERNET && (*link == "wired" || d.iface == *link)).ok_or_else(|| fail("no such adapter"))?;
                    m.devices[i].route = match *mode {
                        "missing" | "missing-only" => Route::Missing,
                        "stuck" | "stuck-only" => Route::Stuck,
                        "local" => Route::Local,
                        "subnet" => Route::Subnet,
                        "ipv6" => Route::Ipv6,
                        "stale" => Route::Stale,
                        _ => Route::Present,
                    };
                    if mode.ends_with("-only") {
                        only = Some((i, *mode == "stuck-only"));
                    }
                }
                ["wired", mode @ ("manual" | "never-default" | "vpn" | "conflict" | "revise" | "replace" | "remove" | "renew")] => {
                    let i = m.devices.iter().position(|d| d.kind == TYPE_ETHERNET).ok_or_else(|| fail("no wired link"))?;
                    match *mode {
                        "remove" => {
                            m.deactivate(i, 0, 0);
                            m.devices[i].details.absent = true;
                            removed = Some(i);
                        }
                        "renew" => *m.devices[i].details.expiry.as_mut().ok_or_else(|| fail("no active lease"))? += 3600,
                        "conflict" => m.devices[i].reason = 64,
                        "replace" => {
                            let other = m.saved.iter().find(|s| s.kind() == TYPE_ETHERNET && Some(s.n) != m.devices[i].active).ok_or_else(|| fail("no second profile"))?;
                            let (number, settings) = (other.n, other.settings.clone());
                            m.devices[i].active = Some(number);
                            m.devices[i].applied = settings;
                        }
                        _ => {
                            let d = &mut m.devices[i];
                            d.version += 1;
                            match *mode {
                                "manual" => {
                                    use olo_system::network::{Addressing, set_addressing_in};
                                    let own = Addressing { manual: true, address: format!("{}/24", d.lease.address), ..Default::default() };
                                    set_addressing_in(&mut d.applied, &own).map_err(fail)?;
                                }
                                "never-default" => _ = d.applied.get_mut("ipv4").unwrap().insert("never-default".into(), true.into()),
                                "vpn" => _ = d.applied.get_mut("connection").unwrap().insert("type".into(), value(Value::from("vpn"))),
                                _ => _ = d.applied.get_mut("ipv4").unwrap().insert("route-metric".into(), 105i64.into()),
                            }
                        }
                    }
                }
                [link, "address", address] => {
                    let d = m.devices.iter_mut().find(|d| d.iface == *link).ok_or_else(|| fail("no such interface"))?;
                    d.lease.address = address.parse::<std::net::Ipv4Addr>().map_err(fail)?.to_string();
                }
                [link @ ("wired" | "wifi"), mode @ ("external" | "refuse-reapply")] => {
                    let i = m.devices.iter().position(|d| d.kind == kind(link)).ok_or_else(|| fail("no such link"))?;
                    m.devices[i].external = *mode == "external";
                    m.refuse_reapply = (*mode == "refuse-reapply").then_some(i);
                }
                [link @ ("wired" | "wifi"), "down"] => {
                    let i = m.devices.iter().position(|d| d.kind == kind(link)).ok_or_else(|| fail("no such link"))?;
                    let (state, reason) = if *link == "wired" { (UNAVAILABLE, CARRIER) } else { (DISCONNECTED, USER_REQUESTED) };
                    m.deactivate(i, state, reason);
                }
                ["wired", "up"] => {
                    let i = m.devices.iter().position(|d| d.kind == TYPE_ETHERNET).ok_or_else(|| fail("no wired link"))?;
                    let n = m.saved.iter().find(|s| s.kind() == TYPE_ETHERNET).map(|s| s.n).ok_or_else(|| fail("no wired connection"))?;
                    m.devices[i].external = false;
                    if m.refuse_reapply == Some(i) {
                        m.refuse_reapply = None;
                    }
                    m.activate(n, i)?;
                }
                ["wifi", "up", ssid @ ..] => {
                    let ssid = ssid.join(" ");
                    let i = m.devices.iter().position(|d| d.kind == TYPE_WIFI).ok_or_else(|| fail("no Wi-Fi adapter"))?;
                    let n = m.saved.iter().find(|s| s.ssid().as_deref() == Some(ssid.as_str())).map(|s| s.n).ok_or_else(|| fail("no such network saved"))?;
                    m.activate(n, i)?;
                }
                ["portal", "off"] => m.portal = None,
                ["portal", url @ ..] => {
                    let i = m.primary().ok_or_else(|| fail("nothing carries the default route"))?;
                    m.portal = Some((i, url.first().map(|u| (*u).to_owned())));
                }
                ["strength", n] => {
                    let strength: u8 = n.parse().map_err(fail)?;
                    let i = m.devices.iter().position(|d| d.kind == TYPE_WIFI).ok_or_else(|| fail("no Wi-Fi adapter"))?;
                    let a = m.devices[i].ap.ok_or_else(|| fail("not joined"))?;
                    m.aps[a].strength = strength.min(100);
                }
                _ => return Err(fail(format!("can't: {what}"))),
            }
            before
        };
        if let Some(i) = removed {
            server.remove::<DeviceObj, _>(dev_path(i).as_str()).await?;
            server.remove::<WiredObj, _>(dev_path(i).as_str()).await?;
        }
        if permissions_changed {
            conn.emit_signal(None::<zbus::names::BusName>, NM_PATH, NM, "CheckPermissions", &()).await?;
        } else if let Some((i, invalidated)) = only {
            let mut changed: HashMap<&str, Value> = HashMap::new();
            let mut named = Vec::new();
            if invalidated {
                named.push("RouteData");
            } else {
                changed.insert("RouteData", Value::from(Vec::<HashMap<String, Value>>::new()));
            }
            conn.emit_signal(None::<zbus::names::BusName>, ip4_path(i).as_str(), "org.freedesktop.DBus.Properties", "PropertiesChanged", &(IP4, changed, named)).await?;
        } else {
            announce(conn, &self.model, before).await;
        }
        Ok(self.model.lock().unwrap().state_json())
    }
}

fn wifi_settings(n: usize, ssid: &str, key_mgmt: &str, enterprise: bool) -> Settings {
    let mut s: Settings = HashMap::new();
    s.insert(
        "connection".into(),
        HashMap::from([
            ("id".into(), value(Value::from(ssid))),
            ("uuid".into(), value(Value::from(uuid(n)))),
            ("type".into(), value(Value::from("802-11-wireless"))),
            ("autoconnect".into(), value(Value::from(true))),
        ]),
    );
    s.insert(
        "802-11-wireless".into(),
        HashMap::from([("ssid".into(), value(Value::from(ssid.as_bytes().to_vec()))), ("mode".into(), value(Value::from("infrastructure"))), ("hidden".into(), value(Value::from(false)))]),
    );
    if enterprise {
        s.insert("802-11-wireless-security".into(), HashMap::from([("key-mgmt".into(), value(Value::from("wpa-eap")))]));
        s.insert("802-1x".into(), HashMap::from([("eap".into(), value(Value::from(vec!["peap"])))]));
    } else if !key_mgmt.is_empty() {
        s.insert("802-11-wireless-security".into(), HashMap::from([("key-mgmt".into(), value(Value::from(key_mgmt)))]));
    }
    s.insert("ipv4".into(), HashMap::from([("method".into(), value(Value::from("auto")))]));
    s
}

/// The connection NetworkManager makes up for a link another program
/// set up: its address as it found it.
fn tun_settings(n: usize, iface: &str, address: &str) -> Settings {
    let mut s: Settings = HashMap::new();
    s.insert(
        "connection".into(),
        HashMap::from([
            ("id".into(), value(Value::from(iface))),
            ("uuid".into(), value(Value::from(uuid(n)))),
            ("type".into(), value(Value::from("tun"))),
            ("interface-name".into(), value(Value::from(iface))),
        ]),
    );
    let address: HashMap<&str, Value> = HashMap::from([("address", Value::from(address)), ("prefix", Value::from(32u32))]);
    s.insert("ipv4".into(), HashMap::from([("method".into(), value(Value::from("manual"))), ("address-data".into(), value(Value::from(vec![address])))]));
    s
}

fn wired_settings(n: usize) -> Settings {
    let mut s: Settings = HashMap::new();
    s.insert(
        "connection".into(),
        HashMap::from([
            ("id".into(), value(Value::from("Wired connection 1"))),
            ("uuid".into(), value(Value::from(uuid(n)))),
            ("type".into(), value(Value::from("802-3-ethernet"))),
            ("autoconnect".into(), value(Value::from(true))),
        ]),
    );
    s.insert("802-3-ethernet".into(), HashMap::new());
    s.insert("ipv4".into(), HashMap::from([("method".into(), value(Value::from("auto")))]));
    s
}

fn main() {
    olo_crash::install();
    let mut address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let mut model = Model {
        refuse_reapply: None,
        permission: "yes".into(),
        saved: Vec::new(),
        next: 0,
        devices: Vec::new(),
        aps: Vec::new(),
        wireless: true,
        dump: None,
        defaults: Vec::new(),
        dock: None,
        vpns: Vec::new(),
        portal: None,
        check_uri: "http://fedoraproject.org/static/hotspot.txt".into(),
        checks: 0,
        dock_speed: 1000,
        device_error: None,
        settings_timeout: None,
        saved_filename: None,
        update2_calls: 0,
        applied_reads: 0,
    };
    let (mut wired, mut radios, mut tell, mut in_range) = (0u8, Vec::new(), None::<String>, Vec::new());
    let mut external = Vec::new();
    let (mut docked, mut extra, mut unsupported, mut explicit) = (false, None, false, false);
    let mut args = std::env::args().skip(1);
    let usage = || -> ! {
        eprintln!(
            "usage: nm-fake [--address ADDRESS] [--network SSID:PASSWORD]… [--enterprise SSID]… [--ap SSID:STRENGTH]… [--wired]… [--wifi SSID | --wifi-adapter]… [--dock [--extra-wired IFACE] | --unsupported] [--external IFACE]… [--check-uri URI] [--dump FILE] | --tell WHAT"
        );
        std::process::exit(2)
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--address" => {
                explicit = true;
                address = args.next().unwrap_or_else(|| usage());
            }
            "--dock" => docked = true,
            "--extra-wired" => extra = Some(args.next().unwrap_or_else(|| usage())),
            "--unsupported" => unsupported = true,
            "--network" => {
                let net = args.next().unwrap_or_else(|| usage());
                let (ssid, psk) = net.split_once(':').unwrap_or((net.as_str(), ""));
                let key_mgmt = if psk.is_empty() { "" } else { "wpa-psk" };
                let n = model.next + 1;
                model.add(wifi_settings(n, ssid, key_mgmt, false), psk.into());
                in_range.push((ssid.to_owned(), None, !psk.is_empty()));
            }
            "--enterprise" => {
                let ssid = args.next().unwrap_or_else(|| usage());
                let n = model.next + 1;
                model.add(wifi_settings(n, &ssid, "wpa-eap", true), String::new());
                in_range.push((ssid, None, true));
            }
            "--ap" => {
                let a = args.next().unwrap_or_else(|| usage());
                let (ssid, strength) = a.rsplit_once(':').unwrap_or((a.as_str(), "50"));
                in_range.push((ssid.to_owned(), Some(strength.parse::<u8>().unwrap_or_else(|_| usage())), true));
            }
            "--wired" if wired < 2 => wired += 1,
            "--wifi" => radios.push(Some(args.next().unwrap_or_else(|| usage()))),
            "--wifi-adapter" => radios.push(None),
            "--external" => external.push(args.next().unwrap_or_else(|| usage())),
            "--dump" => model.dump = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--check-uri" => model.check_uri = args.next().unwrap_or_else(|| usage()),
            "--tell" => tell = Some(args.next().unwrap_or_else(|| usage())),
            _ => usage(),
        }
    }
    if (docked || unsupported || extra.is_some() || tell.as_deref().is_some_and(|w| w.starts_with("dock "))) && (!explicit || !dock::private_bus(&address)) {
        eprintln!("nm-fake: diagnostics need --address unix:path=… on a private test bus");
        std::process::exit(2);
    }
    if let Some(what) = tell {
        let answer = zbus::blocking::connection::Builder::address(address.as_str())
            .and_then(|b| b.build())
            .and_then(|c| c.call_method(Some(NM), CONTROL_PATH, Some("org.olo.NmFake"), "Tell", &(what.as_str(),)).and_then(|r| r.body().deserialize::<String>()));
        match answer {
            Ok(a) => println!("{a}"),
            Err(e) => {
                eprintln!("nm-fake: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if extra.is_some() && !docked {
        usage();
    }
    if docked {
        if model.dump.is_some() || !model.saved.is_empty() || wired != 0 || !radios.is_empty() || !external.is_empty() || unsupported {
            usage();
        }
        wired = 1;
        radios.push(Some("Workshop".into()));
        model.check_uri = "http://connectivity.example.test/check".into();
    } else if !unsupported {
        model.defaults = conf_defaults();
    }
    for (k, (ssid, strength, secure)) in in_range.into_iter().enumerate() {
        if !model.aps.iter().any(|a| a.ssid == ssid) {
            model.aps.push(Ap { ssid, strength: strength.unwrap_or(80u8.saturating_sub(16 * k as u8).max(20)), secure });
        }
    }
    let expiry = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86400;
    for k in 0..wired {
        let n = model.next + 1;
        let mut settings = wired_settings(n);
        settings.get_mut("connection").unwrap().insert("id".into(), value(Value::from(format!("Wired connection {}", k + 1))));
        model.add(settings, String::new());
        model.devices.push(Dev {
            iface: format!("enp{}s0", k + 3),
            kind: TYPE_ETHERNET,
            hw: format!("02:00:00:00:01:{:02}", k + 1),
            state: DISCONNECTED,
            reason: 0,
            active: None,
            applied: Settings::new(),
            ap: None,
            lease: Lease { address: format!("192.168.{}.20", k + 1), gateway: format!("192.168.{}.1", k + 1), dns: vec![format!("192.168.{}.1", k + 1)] },
            default_metric: 100,
            external: false,
            route: Route::Present,
            version: 0,
            attempts: 0,
            reapplied: 0,
            last_reapply: None,
            details: Details { expiry: Some(expiry), ..Details::default() },
        });
        let i = model.devices.len() - 1;
        model.activate(n, i).expect("the wired connection");
    }
    for ssid in radios.iter().flatten() {
        if !model.aps.iter().any(|a| a.ssid == *ssid) {
            model.aps.insert(0, Ap { ssid: ssid.clone(), strength: 80, secure: false });
        }
    }
    for (index, wifi) in radios.iter().enumerate() {
        // The simulated leases start at 10.0.0.42 on a /24.
        if 42 + index >= 255 {
            usage();
        }
        model.devices.push(Dev {
            iface: format!("wlan{index}"),
            kind: TYPE_WIFI,
            hw: format!("02:00:00:00:02:{:02X}", index + 1),
            state: DISCONNECTED,
            reason: 0,
            active: None,
            applied: Settings::new(),
            ap: None,
            lease: Lease { address: format!("10.0.0.{}", 42 + index), gateway: "10.0.0.1".into(), dns: vec!["10.0.0.1".into()] },
            default_metric: 600,
            external: false,
            route: Route::Present,
            version: 0,
            attempts: 0,
            reapplied: 0,
            last_reapply: None,
            details: Details { expiry: Some(expiry), ..Details::default() },
        });
        if let Some(ssid) = wifi {
            let n = match model.saved.iter().find(|s| s.ssid().as_deref() == Some(ssid.as_str())) {
                Some(s) => s.n,
                None => {
                    let n = model.next + 1;
                    model.add(wifi_settings(n, ssid, "", false), String::new())
                }
            };
            let i = model.devices.len() - 1;
            model.activate(n, i).expect("the Wi-Fi network");
        }
    }
    for (k, iface) in external.into_iter().enumerate() {
        let n = model.next + 1;
        model.add(tun_settings(n, &iface, &format!("100.64.0.{}", k + 1)), String::new());
        model.devices.push(Dev {
            iface,
            kind: TYPE_TUN,
            hw: String::new(),
            state: DISCONNECTED,
            reason: 0,
            active: None,
            applied: Settings::new(),
            ap: None,
            lease: Lease { address: String::new(), gateway: String::new(), dns: Vec::new() },
            default_metric: 0,
            external: true,
            route: Route::Present,
            version: 0,
            attempts: 0,
            reapplied: 0,
            last_reapply: None,
            details: Details { expiry: Some(expiry), ..Details::default() },
        });
        let i = model.devices.len() - 1;
        model.activate(n, i).expect("the tunnel");
    }
    if docked && let Err(why) = model.prepare_dock(extra) {
        eprintln!("nm-fake: {why}");
        std::process::exit(2);
    }
    let (saved, devices, aps) = (model.saved.iter().map(|s| s.n).collect::<Vec<_>>(), model.devices.iter().map(|d| d.kind).collect::<Vec<_>>(), model.aps.len());
    model.write_dump();
    let model: Shared = Arc::new(Mutex::new(model));
    let conn = match zbus::blocking::connection::Builder::address(address.as_str()).and_then(|b| b.build()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nm-fake: can't connect on {address}: {e}");
            std::process::exit(1);
        }
    };
    let server = conn.object_server();
    let m = || model.clone();
    if !unsupported {
        server.at(NM_PATH, Nm { model: m() }).expect("NetworkManager");
    }
    server.at(DNS_PATH, dock::DnsManager(m())).expect("DNS configuration");
    let fixture_vpn = model.lock().unwrap().dock.as_ref().map(|d| d.vpn);
    if let Some(vpn) = fixture_vpn {
        server.at(dock::NO_ROUTES, dock::Legacy(Ip4Obj { model: m(), i: 0 })).expect("an older IP configuration");
        server.at(vpn_path(vpn).as_str(), VpnActiveObj { model: m(), n: vpn }).expect("a VPN");
    }
    server.at(SETTINGS_PATH, SettingsObj { model: m() }).expect("settings");
    server.at(CONTROL_PATH, Control { model: m() }).expect("control");
    for n in &saved {
        server.at(conn_path(*n).as_str(), Connection { model: m(), n: *n }).expect("a connection");
    }
    for (i, kind) in devices.iter().enumerate() {
        let p = dev_path(i);
        server.at(p.as_str(), DeviceObj { model: m(), i }).expect("a device");
        match *kind {
            TYPE_ETHERNET => _ = server.at(p.as_str(), WiredObj { model: m(), i }).expect("a wired device"),
            TYPE_WIFI => _ = server.at(p.as_str(), WirelessObj { model: m(), i }).expect("a Wi-Fi device"),
            _ => {}
        }
        server.at(active_path(i).as_str(), ActiveObj { model: m(), i }).expect("an active connection");
        server.at(ip4_path(i).as_str(), Ip4Obj { model: m(), i }).expect("an IPv4 configuration");
        server.at(ip6_path(i).as_str(), dock::Ip6).expect("an IPv6 configuration");
        server.at(dhcp4_path(i).as_str(), Dhcp4Obj { model: m(), i }).expect("a DHCP configuration");
    }
    for i in 0..aps {
        server.at(ap_path(i).as_str(), ApObj { model: m(), i }).expect("an access point");
    }
    if let Err(e) = conn.request_name(NM) {
        eprintln!("nm-fake: can't take {NM} on {address}: {e}");
        std::process::exit(1);
    }
    eprintln!("nm-fake: serving {} saved connections and {} links on {address}", saved.len(), devices.len());
    loop {
        std::thread::park();
    }
}

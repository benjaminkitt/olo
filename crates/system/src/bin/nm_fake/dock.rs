//! A dock and a wireless adapter on one network. The lease describes
//! what the DHCP server offered. The active routes can change without it.

use super::*;
use std::{
    fs,
    io::{self, Write},
    net::Ipv6Addr,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Default)]
pub(super) struct Details {
    pub absent: bool,
    pub generation: Option<usize>,
    pub prefix: Option<u32>,
    pub permanent: Option<String>,
    pub ifindex: u32,
    pub expiry: Option<u64>,
    pub no_lease: bool,
    pub unchecked: bool,
    pub no_dns: bool,
    pub lost_route: bool,
    pub limited: bool,
    pub v6: bool,
    pub v6_limited: bool,
    pub controller: Option<usize>,
    pub table: Option<u32>,
    pub activations: u32,
    pub deactivations: u32,
    pub requested: Option<String>,
    pub requested_device: Option<String>,
    pub refuse: bool,
    pub stuck: bool,
    pub hold: bool,
    pub lost_reply: bool,
    pub missing_applied: bool,
    pub missing_routes: bool,
    pub mismatched_device: bool,
    pub software: bool,
}

pub(super) struct Dock {
    pub next_active: usize,
    pub vpn: usize,
    pub preferred: Option<usize>,
    pub handoff: bool,
    extra: Option<usize>,
    auxiliary: usize,
    split: bool,
    root: PathBuf,
}

impl Dev {
    pub(super) fn permanent(&self) -> &str {
        self.details.permanent.as_deref().unwrap_or(&self.hw)
    }

    pub(super) fn virtual_device(&self) -> bool {
        self.details.software || !matches!(self.kind, TYPE_ETHERNET | TYPE_WIFI)
    }

    pub(super) fn driver(&self) -> &str {
        match self.kind {
            TYPE_ETHERNET if self.details.software => "virtio_net",
            TYPE_ETHERNET if self.details.ifindex == 5 => "igc",
            TYPE_ETHERNET => "r8152",
            TYPE_WIFI => "iwlwifi",
            10 => "bonding",
            11 => "802.1Q",
            13 => "bridge",
            _ => "tun",
        }
    }

    pub(super) fn udi(&self) -> String {
        let path = if self.virtual_device() {
            "virtual"
        } else if self.driver() == "r8152" {
            "pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0"
        } else {
            "pci0000:00/0000:00:1c.0/0000:02:00.0"
        };
        format!("/sys/devices/{path}/net/{}", self.iface)
    }
}

impl Model {
    pub(super) fn present(&self) -> Vec<OwnedObjectPath> {
        self.devices.iter().enumerate().filter(|(_, d)| !d.details.absent).map(|(i, _)| opath(dev_path(i))).collect()
    }

    // A connection acquiring a lease has an active path before it has an address.
    pub(super) fn activation_state(&self, i: usize) -> u32 {
        match self.devices[i].state {
            IP_CONFIG => 1,
            ACTIVATED if self.connected(i) => 2,
            _ => 4,
        }
    }

    pub(super) fn active(&self, i: usize) -> OwnedObjectPath {
        if self.activation_state(i) != 4 { opath(active_path(self.devices[i].details.generation.unwrap_or(i))) } else { root() }
    }

    pub(super) fn active_paths(&self) -> Vec<OwnedObjectPath> {
        (0..self.devices.len()).filter(|&i| self.activation_state(i) != 4).map(|i| self.active(i)).collect()
    }

    pub(super) fn v4(&self, i: usize) -> bool {
        self.connected(i) && !self.ip(i).0.is_empty()
    }

    pub(super) fn config4(&self, i: usize) -> OwnedObjectPath {
        if !self.v4(i) {
            root()
        } else if self.devices[i].details.missing_routes {
            opath(NO_ROUTES)
        } else {
            opath(ip4_path(i))
        }
    }

    pub(super) fn dhcp(&self, i: usize) -> bool {
        self.v4(i) && text_of(&self.devices[i].applied, "ipv4", "method") == "auto"
    }

    pub(super) fn v6(&self, i: usize) -> bool {
        self.connected(i) && (self.devices[i].details.v6 || self.devices[i].route == Route::Ipv6)
    }

    pub(super) fn domains(&self, i: usize) -> Vec<String> {
        if i == 1 && self.dock.as_ref().is_some_and(|dock| dock.split) { vec!["~studio.test".to_owned()] } else { Vec::new() }
    }

    pub(super) fn dns_stamp(&self) -> String {
        let servers = (0..self.devices.len()).map(|i| (self.ip(i).2, self.domains(i), self.v6(i))).collect::<Vec<_>>();
        format!("{servers:?} {:?}", self.vpns)
    }
}

type Record = HashMap<String, OwnedValue>;

pub(super) fn default_route(dest: &str, via: &str, metric: u32, table: Option<u32>) -> Record {
    let mut record = HashMap::from([
        ("dest".into(), value(Value::from(dest))),
        ("prefix".into(), value(Value::from(0u32))),
        ("next-hop".into(), value(Value::from(via))),
        ("metric".into(), value(Value::from(metric))),
    ]);
    if let Some(table) = table {
        record.insert("table".into(), value(Value::from(table)));
    }
    record
}

const V6_ADDRESS: &str = "2001:db8:8::20";
const V6_ROUTER: &str = "fe80::1";
const V6_DNS: &str = "2001:db8:8::53";

/// An old IP configuration can have an address and router but omit RouteData.
pub(super) const NO_ROUTES: &str = "/org/freedesktop/NetworkManager/IP4Config/legacy";
pub(super) struct Legacy(pub Ip4Obj);

#[zbus::interface(name = "org.freedesktop.NetworkManager.IP4Config")]
impl Legacy {
    #[zbus(property)]
    fn address_data(&self) -> Vec<Record> {
        self.0.address_data()
    }

    #[zbus(property)]
    fn gateway(&self) -> String {
        self.0.gateway()
    }

    #[zbus(property)]
    fn nameserver_data(&self) -> Vec<Record> {
        self.0.nameserver_data()
    }
}

pub(super) struct Ip6;

#[zbus::interface(name = "org.freedesktop.NetworkManager.IP6Config")]
impl Ip6 {
    #[zbus(property)]
    fn address_data(&self) -> Vec<Record> {
        vec![HashMap::from([("address".into(), value(Value::from(V6_ADDRESS))), ("prefix".into(), value(Value::from(64u32)))])]
    }

    #[zbus(property)]
    fn route_data(&self) -> Vec<Record> {
        vec![default_route("::", V6_ROUTER, 100, None)]
    }

    #[zbus(property)]
    fn gateway(&self) -> String {
        V6_ROUTER.into()
    }

    #[zbus(property)]
    fn nameserver_data(&self) -> Vec<Record> {
        vec![HashMap::from([("address".into(), value(Value::from(V6_DNS)))])]
    }

    #[zbus(property)]
    fn nameservers(&self) -> Vec<Vec<u8>> {
        vec![V6_DNS.parse::<Ipv6Addr>().unwrap().octets().to_vec()]
    }

    #[zbus(property)]
    fn searches(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn domains(&self) -> Vec<String> {
        Vec::new()
    }
}

pub(super) struct DnsManager(pub Shared);

#[zbus::interface(name = "org.freedesktop.NetworkManager.DnsManager")]
impl DnsManager {
    #[zbus(property)]
    fn configuration(&self) -> Vec<Record> {
        let row = |interface: &str, servers: Vec<String>, domains: Vec<String>, vpn: bool| {
            HashMap::from([
                ("interface".into(), value(Value::from(interface))),
                ("nameservers".into(), value(Value::from(servers))),
                ("domains".into(), value(Value::from(domains))),
                ("priority".into(), value(Value::from(if vpn { -50i32 } else { 100i32 }))),
                ("vpn".into(), value(Value::from(vpn))),
            ])
        };
        let m = self.0.lock().unwrap();
        let mut out = Vec::new();
        for (i, d) in m.devices.iter().enumerate() {
            let mut servers = m.ip(i).2;
            if m.v6(i) {
                servers.push(V6_DNS.to_owned());
            }
            if !servers.is_empty() {
                out.push(row(&d.iface, servers, m.domains(i), false));
            }
        }
        if !m.vpns.is_empty() {
            out.push(row("tun0", vec!["10.85.0.53".to_owned()], vec!["~work.test".to_owned()], true));
        }
        out
    }
}

/// Announce an active connection only while its object can answer. A
/// reactivation gets a new path even on the same adapter and profile.
type Seen = (String, &'static str, &'static str, String);
pub(super) async fn publish(conn: &zbus::Connection, model: &Shared, before: &[Seen], after: &[Seen]) {
    for (path, _, prop, now) in after {
        if !matches!(*prop, "ActiveConnection" | "Managed") {
            continue;
        }
        let Some((_, _, _, was)) = before.iter().find(|(p, _, k, _)| p == path && k == prop) else { continue };
        if was == now {
            continue;
        }
        if *prop == "Managed" {
            let signal = if now == "true" { "DeviceAdded" } else { "DeviceRemoved" };
            let _ = conn.emit_signal(None::<zbus::names::BusName>, NM_PATH, NM, signal, &(opath(path.as_str()),)).await;
            continue;
        }
        let i = number(path).unwrap() - 1;
        if now != "/" {
            conn.object_server().at(now.as_str(), ActiveObj { model: model.clone(), i }).await.expect("the new active connection");
        }
        if was != "/" {
            let _ = conn.object_server().remove::<ActiveObj, _>(was.as_str()).await;
        }
    }
}

// These cases always name a private test bus and a disposable root.
// Refuse to fall back to the session bus or the computer's /sys.
pub(super) fn private_bus(address: &str) -> bool {
    let Some(path) = address.strip_prefix("unix:path=").filter(|a| !a.contains(';')) else { return false };
    let path = Path::new(path.split(',').next().unwrap_or_default());
    path.is_absolute() && !path.starts_with("/run/dbus") && !path.starts_with("/run/user") && fs::symlink_metadata(path).is_ok_and(|s| s.file_type().is_socket() && s.uid() == uid())
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

const WIRED: &str = "enp3s0";
const WIFI: &str = "wlan0";
const FIRST_MAC: &str = "02:00:00:00:01:01";
const OTHER_DOCK: &str = "02:00:00:00:01:05";
const CURRENT: &str = "02:00:00:00:02:01";
const PERMANENT: &str = "02:00:00:00:02:02";
const NEW_MAC: &str = "02:00:00:00:02:03";
const ROUTER: &str = "10.64.8.1";
const ADDRESS: &str = "10.64.8.20";

fn put(settings: &mut Settings, group: &str, key: &str, v: impl Into<OwnedValue>) {
    settings.entry(group.into()).or_default().insert(key.into(), v.into());
}

fn method(settings: &mut Settings, group: &str, name: &str) {
    put(settings, group, "method", value(Value::from(name)));
}

impl Model {
    /// Device numbers 1 and 2 are the dock and its Wi-Fi peer. The
    /// other links, if requested, have their own profiles and leases.
    pub(super) fn prepare_dock(&mut self, extra: Option<String>) -> io::Result<()> {
        let dir = test_root()?;
        for (i, address) in [ADDRESS, "10.64.9.42"].into_iter().enumerate() {
            let d = &mut self.devices[i];
            d.lease = Lease { address: address.into(), gateway: ROUTER.into(), dns: vec!["10.64.8.53".into()] };
            d.details.prefix = Some(23);
            d.details.expiry = Some(seconds() + 3600);
            d.details.ifindex = 3 + i as u32;
            if i == 0 {
                put(&mut d.applied, "connection", "id", value(Value::from("Dock")));
            } else {
                d.details.permanent = Some(PERMANENT.into());
            }
            method(&mut d.applied, "ipv6", "auto");
            self.saved[i].settings = d.applied.clone();
        }
        let extra = if let Some(name) = extra {
            if name.is_empty() || name.len() > 15 || matches!(name.as_str(), WIRED | WIFI | "all" | "default") || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                return Err(io::Error::other("choose another name for --extra-wired"));
            }
            let mut profile = wired_settings(self.next + 1);
            put(&mut profile, "connection", "id", value(Value::from("Office Ethernet")));
            method(&mut profile, "ipv6", "auto");
            let n = self.add(profile, String::new());
            let i = self.devices.len();
            self.devices.push(Dev {
                iface: name,
                kind: TYPE_ETHERNET,
                hw: "02:00:00:00:03:01".into(),
                state: DISCONNECTED,
                reason: 0,
                active: None,
                applied: Settings::new(),
                ap: None,
                lease: Lease { address: "10.80.0.17".into(), gateway: "10.80.0.1".into(), dns: vec!["10.80.0.1".into()] },
                default_metric: 101,
                external: false,
                route: Route::Present,
                version: 0,
                attempts: 0,
                reapplied: 0,
                last_reapply: None,
                details: Details { ifindex: 5, expiry: Some(seconds() + 3600), ..Details::default() },
            });
            self.activate(n, i).expect("a second Ethernet adapter");
            self.devices[i].default_metric = 101;
            Some(i)
        } else {
            None
        };
        let auxiliary = self.devices.len();
        self.devices.push(Dev {
            iface: "test0".into(),
            kind: TYPE_TUN,
            hw: String::new(),
            state: DISCONNECTED,
            reason: 0,
            active: None,
            applied: Settings::new(),
            ap: None,
            lease: Lease { address: "10.86.0.2".into(), gateway: String::new(), dns: Vec::new() },
            default_metric: 0,
            external: true,
            route: Route::Present,
            version: 0,
            attempts: 0,
            reapplied: 0,
            last_reapply: None,
            details: Details { ifindex: 7, absent: true, ..Details::default() },
        });
        self.add(tun_settings(self.next + 1, "test0", "10.86.0.2"), String::new());
        let mut tunnel = Settings::new();
        put(&mut tunnel, "connection", "type", value(Value::from("vpn")));
        put(&mut tunnel, "connection", "id", value(Value::from("Studio VPN")));
        put(&mut tunnel, "connection", "uuid", value(Value::from(uuid(self.next + 1))));
        put(&mut tunnel, "vpn", "service-type", value(Value::from("org.freedesktop.NetworkManager.openvpn")));
        let vpn = self.add(tunnel, String::new());
        self.dock = Some(Dock { root: dir, preferred: None, handoff: false, extra, auxiliary, vpn, split: false, next_active: self.devices.len() });
        self.write_devices()?;
        self.write_events("healthy")
    }

    pub(super) fn renewed(&mut self, i: usize) -> zbus::fdo::Result<()> {
        let Some(dock) = &mut self.dock else { return Ok(()) };
        let details = &mut self.devices[i].details;
        if details.hold {
            self.devices[i].state = IP_CONFIG;
            return Ok(());
        }
        if details.stuck {
            return Ok(());
        }
        details.expiry = Some(seconds() + 3600);
        details.lost_route = false;
        details.limited = false;
        details.no_lease = false;
        details.unchecked = false;
        details.no_dns = false;
        if i == 0 {
            dock.handoff = false;
            dock.preferred = None;
            self.write_events("healthy").map_err(fail)?;
        }
        Ok(())
    }

    pub(super) fn change_dock(&mut self, case: &str) -> zbus::fdo::Result<()> {
        let Some(dock) = &self.dock else { return Err(fail("start nm-fake with --dock")) };
        let (aux, extra, vpn) = (dock.auxiliary, dock.extra, dock.vpn);
        match case {
            "finish" if self.devices[0].state == IP_CONFIG => {
                self.devices[0].details.hold = false;
                self.devices[0].state = ACTIVATED;
                self.renewed(0)?;
                return self.write_devices().map_err(fail);
            }
            "refuse" | "accept" | "stuck" | "hold" | "lost-reply" => {
                self.devices[0].details.lost_reply = case == "lost-reply";
                self.devices[0].details.hold = case == "hold";
                self.devices[0].details.refuse = case == "refuse";
                self.devices[0].details.stuck = case == "stuck";
                return Ok(());
            }
            "unplug" => {
                self.deactivate(0, UNAVAILABLE, CARRIER);
                self.devices[0].details.absent = true;
                self.dock.as_mut().unwrap().preferred = Some(1);
                return self.write_devices().map_err(fail);
            }
            "randomize" => {
                self.devices[1].hw = if self.devices[1].hw == CURRENT { NEW_MAC } else { CURRENT }.to_owned();
                return self.write_devices().map_err(fail);
            }
            "failover" if self.devices[0].details.lost_route && self.connected(0) => {
                // The later handoff belongs to the same incident. Keep the
                // original event times, addresses and activation path.
                let dock = self.dock.as_mut().unwrap();
                dock.handoff = false;
                dock.preferred = Some(1);
                return Ok(());
            }
            "prefer-extra" if extra.is_none() => return Err(fail("start nm-fake with --extra-wired NAME")),
            "healthy" | "conflict" | "failover" | "prefer-wifi" | "prefer-extra" | "missing-route" | "route-drop" | "no-dhcp" | "unchecked-dhcp" | "no-dns" | "dns-failure" | "dns-recovered"
            | "split-dns" | "split-dns-failure" | "dns6-failure" | "local-only" | "ipv6-only" | "static" | "external" | "permanent" | "stale" | "wrong-profile" | "missing-history"
            | "no-permanent" | "no-applied" | "no-route-data" | "mismatch" | "virtual-nic" | "repeated-unscoped" | "repeated" | "vpn" | "bridge" | "bond" | "vlan" | "vm" | "policy" | "replug"
            | "replace" => {}
            _ => return Err(fail(format!("unknown dock case: {case}"))),
        }

        self.portal = None;
        self.vpns.clear();
        self.deactivate(aux, DISCONNECTED, 0);
        self.devices[aux].details.absent = true;
        let dock = self.dock.as_mut().unwrap();
        dock.handoff = case == "conflict";
        dock.preferred = match case {
            "prefer-wifi" | "failover" | "policy" => Some(1),
            "prefer-extra" => extra,
            _ => None,
        };
        dock.split = matches!(case, "split-dns" | "split-dns-failure");
        if case == "vpn" {
            self.vpns.push(vpn);
        }
        if matches!(case, "bridge" | "bond" | "vlan" | "vm") {
            let (kind, name, family) = match case {
                "bridge" => (13, "br0", "bridge"),
                "bond" => (10, "bond0", "bond"),
                "vlan" => (11, "vlan42", "vlan"),
                _ => (TYPE_TUN, "vnet0", "tun"),
            };
            self.devices[aux].kind = kind;
            self.devices[aux].iface = name.into();
            self.devices[aux].details.absent = false;
            let n = aux + 1;
            let mut profile = tun_settings(n, name, "10.86.0.2");
            put(&mut profile, "connection", "type", value(Value::from(family)));
            if case == "vlan" {
                put(&mut profile, "vlan", "parent", value(Value::from(WIRED)));
                put(&mut profile, "vlan", "id", 42u32);
            }
            self.saved.iter_mut().find(|s| s.n == n).ok_or_else(|| fail("missing virtual profile"))?.settings = profile;
            self.activate(n, aux)?;
        }
        let return_dock = !self.connected(0) || matches!(case, "replug" | "replace");
        self.devices[0].details.absent = false;
        if return_dock || matches!(case, "conflict" | "external" | "static" | "permanent" | "stale" | "wrong-profile" | "missing-history" | "no-dhcp" | "unchecked-dhcp" | "missing-route") {
            self.activate(1, 0)?;
        }
        if return_dock {
            let d = &mut self.devices[0];
            d.details.ifindex += 5;
            if case == "replace" {
                d.hw = if d.hw == FIRST_MAC { OTHER_DOCK } else { FIRST_MAC }.to_owned();
            }
        }
        if !self.connected(1) {
            self.activate(2, 1)?;
        }
        let profile = self.saved(1).ok_or_else(|| fail("missing dock profile"))?.settings.clone();
        self.devices[1].details.permanent = Some(if case == "no-permanent" { String::new() } else { PERMANENT.to_owned() });
        let controller = self.devices[aux].iface.clone();
        let d = &mut self.devices[0];
        d.details.missing_applied = case == "no-applied";
        d.details.missing_routes = case == "no-route-data";
        d.details.mismatched_device = case == "mismatch";
        d.details.software = case == "virtual-nic";
        d.applied = profile;
        d.details.unchecked = case == "unchecked-dhcp";
        d.details.no_lease = case == "no-dhcp" || d.details.unchecked;
        d.details.no_dns = case == "no-dns";
        d.details.lost_route = matches!(case, "conflict" | "failover" | "missing-route" | "external" | "static" | "permanent" | "stale" | "wrong-profile" | "missing-history" | "route-drop");
        d.details.limited = d.details.lost_route || d.details.no_lease || d.details.no_dns || matches!(case, "dns-failure" | "split-dns-failure" | "dns-recovered");
        d.details.controller = matches!(case, "bridge" | "bond").then_some(aux);
        d.details.table = (case == "policy").then_some(120);
        d.details.v6 = matches!(case, "ipv6-only" | "dns6-failure");
        d.details.v6_limited = case == "dns6-failure";
        if matches!(case, "bridge" | "bond") {
            put(&mut d.applied, "connection", "controller", value(Value::from(controller.as_str())));
            put(&mut d.applied, "connection", "port-type", value(Value::from(case)));
        }
        if case == "policy" {
            put(&mut d.applied, "ipv4", "route-table", 120u32);
        }
        if case == "local-only" {
            put(&mut d.applied, "ipv4", "never-default", true);
        }
        if case == "ipv6-only" {
            method(&mut d.applied, "ipv4", "disabled");
            method(&mut d.applied, "ipv6", "auto");
        }
        if case == "static" {
            method(&mut d.applied, "ipv4", "manual");
            let address = HashMap::from([("address", Value::from(ADDRESS)), ("prefix", Value::from(23u32))]);
            put(&mut d.applied, "ipv4", "address-data", value(Value::from(vec![address])));
            put(&mut d.applied, "ipv4", "gateway", value(Value::from(ROUTER)));
        }
        self.write_devices().map_err(fail)?;
        self.write_events(case).map_err(fail)
    }
}

fn test_root() -> io::Result<PathBuf> {
    let root = std::env::var_os("OLO_NET_ROOT").map(PathBuf::from).ok_or_else(|| io::Error::other("--dock needs OLO_NET_ROOT"))?;
    if !root.is_absolute()
        || root.parent().is_none()
        || root.canonicalize()? != root
        || root.metadata()?.uid() != uid()
        || root.starts_with("/proc")
        || root.starts_with("/sys")
        || std::env::var_os("HOME").is_some_and(|home| root == Path::new(&home))
    {
        return Err(io::Error::other("use a private folder for OLO_NET_ROOT"));
    }
    // A fresh fixture, or a restart of this same fixture.
    let mark = root.join(".nm-fake");
    if root.read_dir()?.next().is_some() {
        if !mark.symlink_metadata().is_ok_and(|s| s.is_file() && s.uid() == uid() && s.len() == 5) || fs::read(&mark)? != b"dock\n" {
            return Err(io::Error::other("use a new folder for OLO_NET_ROOT"));
        }
    } else {
        fs::File::create_new(mark)?.write_all(b"dock\n")?;
    }
    Ok(root)
}

fn directory(root: &Path, relative: &str) -> io::Result<PathBuf> {
    let mut dir = root.to_owned();
    for name in relative.split('/') {
        if matches!(name, "" | "." | "..") {
            return Err(io::Error::other("invalid fixture directory"));
        }
        dir.push(name);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let s = dir.symlink_metadata()?;
                if !s.is_dir() || s.uid() != uid() {
                    return Err(io::Error::other("fixture directory was replaced"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(dir)
}

fn write_fixture(dir: &Path, file: &str, body: &str) -> io::Result<()> {
    let path = dir.join(file);
    let mut output = tempfile::NamedTempFile::new_in(dir)?;
    output.write_all(body.as_bytes())?;
    output.persist(path)?;
    Ok(())
}

fn keep_setting(dir: &Path, file: &str, default: &str) -> io::Result<()> {
    match fs::File::create_new(dir.join(file)) {
        Ok(mut f) => f.write_all(default.as_bytes()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

impl Model {
    fn write_devices(&self) -> io::Result<()> {
        let root = &self.dock.as_ref().unwrap().root;
        let boot = directory(root, "proc/sys/kernel/random")?;
        keep_setting(&boot, "boot_id", "7dc21e01-24ab-4430-be56-000000000001\n")?;
        let sys = directory(root, "sys/class/net")?;
        let conf = directory(root, "proc/sys/net/ipv4/conf")?;
        let controls = |name: &str| -> io::Result<()> {
            let dir = directory(&conf, name)?;
            keep_setting(&dir, "arp_ignore", "0\n")?;
            keep_setting(&dir, "arp_announce", "0\n")
        };
        controls("all")?;
        controls("default")?;
        let parked = directory(root, "run/olo-nm-test")?;
        for d in &self.devices {
            if !matches!(d.kind, TYPE_ETHERNET | TYPE_WIFI) {
                continue;
            }
            let name = &d.iface;
            if d.details.absent {
                for (base, kind) in [(&sys, "sys"), (&conf, "conf")] {
                    if base.join(name).try_exists()? {
                        fs::rename(base.join(name), parked.join(format!("{kind}-{}", d.details.ifindex)))?;
                    }
                }
                continue;
            }
            let dir = directory(&sys, name)?;
            directory(&dir, "device")?;
            if d.kind == TYPE_WIFI {
                directory(&dir, "wireless")?;
            }
            for field in ["ifindex", "iflink"] {
                write_fixture(&dir, field, &format!("{}\n", d.details.ifindex))?;
            }
            write_fixture(&dir, "type", "1\n")?;
            write_fixture(&dir, "address", &format!("{}\n", d.hw))?;
            write_fixture(&dir, "perm_address", &format!("{}\n", d.permanent()))?;
            controls(name)?;
        }
        Ok(())
    }

    fn write_events(&self, case: &str) -> io::Result<()> {
        let root = &self.dock.as_ref().unwrap().root;
        let dir = directory(root, "run/olo-nm-test")?;
        if matches!(case, "missing-history" | "route-drop") {
            return match fs::remove_file(dir.join("events.jsonl")) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            };
        }
        let mut boot = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime writes to the timespec above.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut boot) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mono = boot.tv_sec as u64 * 1_000_000 + boot.tv_nsec as u64 / 1_000;
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let mut lines = String::new();
        let mut event = |ago_ms: u64, interface: &str, profile: Option<usize>, message: String| {
            let v = serde_json::json!({
                "interface":interface, "profile":profile.map(uuid), "message":message,
                "at_ms":wall.saturating_sub(ago_ms), "monotonic_us":mono.saturating_sub(ago_ms*1000),
            });
            lines.push_str(&v.to_string());
            lines.push('\n');
        };
        let activation = |name: &str, n: usize, label: &str| format!("device ({name}): Activation: starting connection '{label}' ({})", uuid(n));
        let lease = || format!("dhcp4 ({WIRED}): state changed new lease, address={ADDRESS}");
        let activated = || format!("device ({WIRED}): Activation: successful, device activated.");
        let lost = || format!("platform: ({WIRED}) signal: route   4 removed: type unicast 0.0.0.0/0 via {ROUTER} dev {} metric 100 mss 0 rt-src dhcp", self.devices[0].details.ifindex);
        let conflict = |mac: &str| format!("device ({WIRED}): conflict detected for IP address {ADDRESS} with host {mac}");
        let wifi = &self.devices[1].hw;
        let since = if case == "stale" { 7_200_000 } else { 0 };
        if matches!(case, "repeated" | "repeated-unscoped") {
            for ago in [180_000, 120_000, 60_000] {
                event(ago + 30_000, WIRED, Some(1), activation(WIRED, 1, "Dock"));
                event(ago + 29_500, WIRED, None, lease());
                event(ago + 29_400, WIRED, Some(1), activated());
                event(ago, WIRED, (case == "repeated").then_some(1), lost());
            }
        }
        event(since + 2800, WIFI, Some(2), activation(WIFI, 2, "Workshop"));
        event(since + 2700, WIFI, Some(2), format!("device ({WIFI}): set-hw-addr: set-cloned MAC address to {wifi} (stable-ssid)"));
        event(since + 2400, WIFI, Some(2), format!("device ({WIFI}): Activation: successful, device activated."));
        event(since + 1200, WIRED, Some(1), activation(WIRED, 1, "Dock"));
        if self.devices[0].details.no_lease {
            event(250, WIRED, Some(1), format!("device ({WIRED}): ip:dhcp4: DHCP failing: timeout getting lease"));
        } else {
            if self.dhcp(0) {
                event(since + 1050, WIRED, None, lease());
            }
            event(since + 1000, WIRED, Some(1), activated());
        }
        if matches!(case, "conflict" | "failover" | "static" | "external" | "stale" | "permanent" | "wrong-profile") {
            let other = match case {
                "external" | "static" => "02:00:00:ee:ee:04",
                "permanent" => PERMANENT,
                _ => wifi,
            };
            event(since + 982, WIRED, Some(if case == "wrong-profile" { 99 } else { 1 }), conflict(other));
        }
        if self.devices[0].details.lost_route {
            event(since + 900, WIRED, None, lost());
        }
        if matches!(case, "dns-failure" | "split-dns-failure" | "dns6-failure" | "dns-recovered") {
            let family = if case == "dns6-failure" { "IPv6" } else { "IPv4" };
            event(200, WIRED, None, format!("connectivity: ({WIRED},{family},7) check completed: LIMITED; resolve-error"));
        }
        if matches!(case, "dns-failure" | "dns-recovered") {
            // Another interface's check cannot clear this link's failure.
            let link = if case == "dns-recovered" { WIRED } else { WIFI };
            event(100, link, None, format!("connectivity: ({link},IPv4,8) check completed: FULL; expected response"));
        }
        if case == "stale" {
            event(1200, WIRED, Some(1), activation(WIRED, 1, "Dock"));
            event(1050, WIRED, None, lease());
            event(1000, WIRED, Some(1), activated());
        }
        write_fixture(&dir, "events.jsonl", &lines)
    }
}

//! One read of NetworkManager's current links. Optional fields stay unknown
//! when an older service omits a property or a device disappears mid-read.

use super::*;

/// Live state of one address family, independent of the other family.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Family {
    /// NetworkManager's applied method, such as auto, manual or disabled.
    pub method: Option<String>,
    pub connectivity: Option<u32>,
    pub addresses: Vec<String>,
    pub gateway: Option<String>,
    pub gateway_known: bool,
    pub dns: Vec<String>,
    /// True only for a reported default route in the main table.
    pub default: Option<bool>,
    /// True when the complete route list is known to be empty.
    pub routes_empty: bool,
    pub metric: Option<u32>,
    pub never_default: Option<bool>,
    pub ignore_auto_routes: Option<bool>,
    /// Applied route metric. -1 selects NetworkManager's automatic metric.
    pub route_metric: Option<i64>,
    pub route_table: Option<u32>,
    pub policy_routing: Option<bool>,
    /// A DHCP configuration with lease data. None when it could not be read.
    pub dhcp: Option<bool>,
    pub lease_address: Option<String>,
    pub lease_router: Option<String>,
    /// A list of routers cannot identify a particular lost default.
    pub multiple_lease_routers: bool,
    /// Expiration in Unix seconds, only if the lease states an absolute time.
    pub expiry: Option<i64>,
    pub addresses_known: bool,
    pub dns_known: bool,
}

/// A device and the active connection NetworkManager associates with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedDevice {
    pub device: Device,
    pub active: Option<String>,
    pub profile: Option<String>,
    pub uuid: Option<String>,
    pub current_mac: Option<String>,
    pub permanent_mac: Option<String>,
    pub udi: Option<String>,
    pub driver: Option<String>,
    pub physical: Option<bool>,
    pub managed: Option<bool>,
    pub flags: Option<u32>,
    pub v4: Family,
    pub v6: Family,
    pub complex: bool,
    pub ssid: Option<String>,
    pub ap: Option<String>,
    pub strength: Option<u32>,
    /// NetworkManager's last completed Wi-Fi scan, in boot milliseconds.
    /// A radio that has never scanned reports -1.
    pub last_scan: Option<i64>,
}

impl ObservedDevice {
    /// A link can need sign-in even when another adapter has Internet access.
    pub fn behind_portal(&self) -> bool {
        [self.v4.connectivity, self.v6.connectivity].contains(&Some(CONNECTIVITY_PORTAL))
    }
}

/// NetworkManager may assign the old device and profile paths to a different
/// dock. Only restore an edit on the same adapter and saved connection.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WiredProfile {
    mac: String,
    uuid: String,
}

pub const MANAGER_CHANGED: &str = "NetworkManager restarted while reading the connections";
pub const WIRED_CHANGED: &str = "The Ethernet adapter or its connection changed.";

impl WiredProfile {
    pub fn find(devices: &[ObservedDevice], path: &str, profile: &str) -> Option<Self> {
        let d = devices.iter().find(|d| d.device.path == path && d.device.kind == Kind::Ethernet)?;
        if d.profile.as_deref() != Some(profile) || d.physical != Some(true) || d.active.is_none() {
            return None;
        }
        let mac = d.permanent_mac.as_ref()?.to_ascii_lowercase();
        if devices.iter().any(|other| other.device.path != path && other.permanent_mac.as_ref().is_some_and(|m| m.eq_ignore_ascii_case(&mac))) {
            return None;
        }
        let uuid = d.uuid.clone().filter(|u| !u.is_empty())?;
        Some(Self { mac, uuid })
    }

    /// An earlier Preferences supplied the adapter identity without its original settings.
    pub fn apply(&self, device: &str, profile: &str, ipv4: &Addressing) -> Result<()> {
        apply_wired(device, profile, Some(self), None, ipv4)
    }
}

/// Repeat the same checks after an administrator prompt as in Preferences.
/// The saved values the person actually edited are required on the wire.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct WiredEdit {
    pub device: String,
    pub profile: String,
    pub owner: String,
    pub identity: Option<WiredProfile>,
    pub before: Addressing,
    pub ipv4: Addressing,
}

impl WiredEdit {
    pub fn apply(&self) -> Result<()> {
        apply_wired(&self.device, &self.profile, self.identity.as_ref(), Some((&self.owner, &self.before)), &self.ipv4)
    }
}

fn apply_wired(device: &str, profile: &str, identity: Option<&WiredProfile>, original: Option<(&str, &Addressing)>, ipv4: &Addressing) -> Result<()> {
    let changed = || zbus::Error::Failure(WIRED_CHANGED.into());
    let c = conn()?;
    let now = read(c)?;
    let owner = now.owner.ok_or_else(changed)?;
    if original.is_some_and(|(was, _)| was != owner) {
        return Err(zbus::Error::Failure(MANAGER_CHANGED.into()));
    }
    let d = now.devices.iter().find(|d| d.device.path == device && d.device.kind == Kind::Ethernet).ok_or_else(changed)?;
    if WiredProfile::find(&now.devices, device, profile).as_ref() != identity || d.active.is_some() && d.profile.as_deref() != Some(profile) {
        return Err(changed());
    }
    let wire = Wire { c, owner, end: Instant::now() + bus::ANSWER };
    let mut args = Props::new();
    // Where NetworkManager exposes the saved connection's version, keep
    // Update2 from racing another editor after the last GetSettings.
    let storage = original.map(|_| wire.all(profile, CONNECTION)).transpose()?;
    if let Some(version) = storage.as_ref().and_then(|info| field::<u64>(info, "VersionId")).filter(|v| *v != 0) {
        args.insert("version-id".into(), owned(Value::from(version))?);
    }
    let mut saved: Settings = wire.call(profile, CONNECTION, "GetSettings", &())?;
    let connection = saved.get("connection").ok_or_else(changed)?;
    let uuid = text(connection, "uuid").ok_or_else(changed)?;
    let before = addressing_of(&saved);
    if text(connection, "type").as_deref() != Some("802-3-ethernet")
        || d.uuid.as_ref().is_some_and(|id| id != &uuid)
        || identity.is_some_and(|id| id.uuid != uuid)
        || original.is_some_and(|(_, was)| before != *was)
    {
        return Err(changed());
    }
    check_aliases(&saved, || storage.or_else(|| wire.all(profile, CONNECTION).ok()))?;
    write_addressing(&mut saved, &before, ipv4)?;
    let check = || {
        let link = wire.all(device, DEVICE)?;
        let active = field::<OwnedObjectPath>(&link, "ActiveConnection").ok_or_else(changed)?;
        if active.as_str() != d.active.as_deref().unwrap_or("/") || wire.name_owner()? != wire.owner {
            return Err(changed());
        }
        if let Some(id) = identity {
            let hardware = wire.all(device, WIRED)?;
            if !mac(&hardware, "PermHwAddress").is_some_and(|m| m.eq_ignore_ascii_case(&id.mac)) {
                return Err(changed());
            }
        }
        if d.active.is_none() {
            // A disconnected adapter can still edit its first available
            // profile. It has no live connection to reapply.
            let choices = field::<Vec<OwnedObjectPath>>(&link, "AvailableConnections").ok_or_else(changed)?;
            if choices.first().map(|path| path.as_str()) != Some(profile) {
                return Err(changed());
            }
        }
        Ok(())
    };
    check()?;
    let _: Props = wire.call(profile, CONNECTION, "Update2", &(saved, 1u32, args))?;
    if d.active.is_some() {
        check()?;
        wire.call::<_, ()>(device, DEVICE, "Reapply", &(Settings::new(), 0u64, 0u32))?;
    }
    Ok(())
}

/// A worker snapshot. `primary` is the active connection's object path.
/// `primary_device` is absent if that connection has no unambiguous device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    pub links: Links,
    /// Unique bus name of the NetworkManager instance that supplied this snapshot.
    pub owner: Option<String>,
    pub devices: Vec<ObservedDevice>,
    pub primary: Option<String>,
    pub primary_device: Option<String>,
    pub connectivity: Option<u32>,
    pub split_dns: Option<bool>,
    pub external_tunnels_only: bool,
    pub complex: bool,
    pub paths: Vec<String>,
    pub wireless_enabled: Option<bool>,
    pub wireless_hardware: Option<bool>,
}

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Instant;
use zbus::blocking::Connection;

const IP6: &str = "org.freedesktop.NetworkManager.IP6Config";
const DHCP6: &str = "org.freedesktop.NetworkManager.DHCP6Config";
const DNS: &str = "org.freedesktop.NetworkManager.DnsManager";
const DNS_PATH: &str = "/org/freedesktop/NetworkManager/DnsManager";
const DBUS: &str = "org.freedesktop.DBus";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

type Props = HashMap<String, OwnedValue>;
type Rows = Vec<Props>;

/// Read from the same bus as the Network panel. Call on a worker.
pub fn current() -> Result<Observation> {
    read(conn()?)
}

/// Read the live devices without enumerating nearby access points or saved profiles.
pub fn read(c: &Connection) -> Result<Observation> {
    snapshot(c, false).map(|(o, _)| o)
}

/// The panel also lists nearby networks. Reuse the active access points
/// already read for the tray, including their security information.
pub(super) fn for_status(c: &Connection) -> Result<(Observation, Vec<Network>)> {
    snapshot(c, true)
}

fn snapshot(c: &Connection, scan: bool) -> Result<(Observation, Vec<Network>)> {
    let mut wire = Wire { c, owner: String::new(), end: Instant::now() + bus::ANSWER };
    wire.owner = wire.name_owner()?;
    let mut aps = HashMap::new();
    let mut o = wire.observe(&mut aps)?;
    let networks = if scan { wire.networks(&o, &mut aps)? } else { Vec::new() };
    // Object paths can be reused when the service restarts.
    if wire.name_owner()? != wire.owner {
        return Err(zbus::Error::Failure(MANAGER_CHANGED.into()));
    }
    o.owner = Some(wire.owner);
    Ok((o, networks))
}

/// Target the service that reported the adapter. A replacement can
/// reuse its object path. The acknowledgment has its own time limit.
pub fn request_scan(owner: &str, device: &str) -> Result<()> {
    let wire = Wire { c: conn()?, owner: owner.to_owned(), end: Instant::now() + bus::ANSWER };
    wire.call(device, WIRELESS, "RequestScan", &(Props::new(),))
}

/// All profile reads for one Network Preferences refresh share a deadline
/// and stay with the NetworkManager instance that reported the devices.
pub struct Profiles(ProfileSource);

enum ProfileSource {
    Direct(&'static Connection),
    Snapshot(Wire<'static>),
}

impl Profiles {
    pub fn for_status(status: &Status) -> Result<Self> {
        let owner = status.owner.clone().ok_or_else(|| zbus::Error::Failure(MANAGER_CHANGED.into()))?;
        Ok(Self(ProfileSource::Snapshot(Wire { c: conn()?, owner, end: Instant::now() + bus::ANSWER })))
    }

    // Direct lookups outside a panel refresh keep their existing behavior.
    pub(super) fn direct() -> Result<Self> {
        Ok(Self(ProfileSource::Direct(conn()?)))
    }

    pub(super) fn call<B, R>(&self, path: &str, interface: &str, method: &str, args: &B) -> Result<R>
    where
        B: serde::Serialize + zvariant::DynamicType,
        R: for<'d> serde::Deserialize<'d> + zvariant::Type,
    {
        match &self.0 {
            ProfileSource::Snapshot(wire) => wire.call(path, interface, method, args),
            ProfileSource::Direct(c) => bus::call(c, DEST, path, interface, method, args),
        }
    }

    pub(super) fn property<T: TryFrom<OwnedValue>>(&self, path: &str, interface: &str, name: &str) -> Result<T>
    where
        T::Error: Into<zbus::Error>,
    {
        let v: OwnedValue = self.call(path, PROPERTIES, "Get", &(interface, name))?;
        T::try_from(v).map_err(Into::into)
    }

    pub(super) fn settings(&self, profile: &str) -> Result<Settings> {
        self.call(profile, CONNECTION, "GetSettings", &())
    }

    pub fn profile_of(&self, device: &str) -> Result<Option<String>> {
        super::read_profile(self, device)
    }

    pub fn addressing(&self, profile: &str) -> Result<Addressing> {
        Ok(addressing_of(&self.settings(profile)?))
    }

    pub fn vpns(&self) -> Result<Vec<Vpn>> {
        super::read_vpns(self)
    }

    pub fn hotspot(&self) -> Result<Option<Hotspot>> {
        super::read_hotspot(self)
    }
}

struct Wire<'a> {
    c: &'a Connection,
    owner: String,
    end: Instant,
}

impl Wire<'_> {
    // Give the entire snapshot one deadline. Calls to the unique name
    // cannot start NetworkManager or reach its replacement.
    fn call<B, R>(&self, path: &str, interface: &str, method: &str, args: &B) -> Result<R>
    where
        B: serde::Serialize + zvariant::DynamicType,
        R: for<'d> serde::Deserialize<'d> + zvariant::Type,
    {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
        }
        let destination = if interface == DBUS { DBUS } else { &self.owner };
        let reply = self.c.inner().call_method(Some(destination), path, Some(interface), method, args);
        let late = async {
            async_io::Timer::after(left).await;
            Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
        };
        zbus::block_on(futures_lite::future::or(reply, late))?.body().deserialize()
    }

    fn name_owner(&self) -> Result<String> {
        self.call("/org/freedesktop/DBus", DBUS, "GetNameOwner", &(DEST,))
    }

    fn all(&self, path: &str, interface: &str) -> Result<Props> {
        self.call(path, PROPERTIES, "GetAll", &(interface,))
    }

    fn observe(&self, aps: &mut HashMap<String, Props>) -> Result<Observation> {
        let root = self.all(NM_PATH, NM)?;
        let devices = match field::<Vec<OwnedObjectPath>>(&root, "Devices") {
            Some(devices) => devices,
            None => self.call(NM_PATH, NM, "GetDevices", &())?,
        };
        let mut o = Observation {
            primary: object(&root, "PrimaryConnection"),
            connectivity: connectivity(&root, "Connectivity"),
            wireless_enabled: field(&root, "WirelessEnabled"),
            wireless_hardware: field(&root, "WirelessHardwareEnabled"),
            paths: vec![NM_PATH.to_owned(), DNS_PATH.to_owned()],
            ..Observation::default()
        };
        let mut actives = HashMap::new();
        let mut tunnels = HashSet::new();
        if let Some(paths) = field::<Vec<OwnedObjectPath>>(&root, "ActiveConnections") {
            for path in paths {
                let active = self.all(path.as_str(), ACTIVE).unwrap_or_default();
                o.paths.push(path.to_string());
                // Only an external TUN without a default can be independent
                // of Ethernet. Verify its device before allowing that exception.
                if text(&active, "Type").as_deref() == Some("tun")
                    && field::<u32>(&active, "State") == Some(2)
                    && field::<u32>(&active, "StateFlags").is_some_and(|flags| flags & EXTERNAL != 0)
                    && ["Vpn", "Default", "Default6"].iter().all(|key| field::<bool>(&active, key) == Some(false))
                    && object(&active, "Controller").is_none()
                    && object(&active, "Master").is_none()
                {
                    tunnels.insert(path.to_string());
                } else {
                    o.complex |= complex_active(&active);
                }
                actives.insert(path.to_string(), active);
            }
        } else {
            o.complex = true;
        }
        let has_tunnels = !tunnels.is_empty();
        let mut portals = HashMap::new();
        for path in devices {
            let p = path.as_str();
            o.paths.push(p.to_owned());
            let Ok(props) = self.all(p, DEVICE) else {
                o.complex = true;
                continue;
            };
            let active = object(&props, "ActiveConnection");
            if let Some(a) = active.as_ref()
                && !actives.contains_key(a)
            {
                // Activation changed during the read. Keep the visible facts
                // but leave any action for a coherent snapshot.
                o.complex = true;
                o.paths.push(a.clone());
                actives.insert(a.clone(), self.all(a, ACTIVE).unwrap_or_default());
            }
            let source = active.as_ref().and_then(|a| actives.get(a));
            if source.is_some_and(|a| text(a, "Type").as_deref() == Some("loopback")) {
                continue;
            }
            let device = self.device(p, &props, source, aps, &mut o.paths, &mut portals);
            if device.device.kind != Kind::Other || device.active.is_some() {
                if let Some(path) = &device.active
                    && device.physical == Some(false)
                {
                    o.complex |= !tunnels.remove(path)
                        || device.device.kind != Kind::Other
                        || !device.device.connected()
                        || !source.is_some_and(|s| active_device(s, p, Kind::Other))
                        || device.v4.addresses.is_empty()
                        || [&device.v4, &device.v6].iter().any(|f| !f.addresses_known || !f.routes_empty || !f.gateway_known || f.gateway.is_some());
                }
                o.devices.push(device);
            }
        }
        if let Some(primary) = &o.primary {
            let mut candidates = o.devices.iter().filter(|d| d.active.as_ref() == Some(primary));
            if let Some(link) = candidates.next()
                && candidates.next().is_none()
                && link.device.connected()
                && actives.get(primary).is_some_and(|a| active_device(a, &link.device.path, link.device.kind))
            {
                o.primary_device = Some(link.device.path.clone());
            } else {
                o.complex = true;
            }
        }
        o.external_tunnels_only = has_tunnels && !o.complex && tunnels.is_empty();
        o.complex |= has_tunnels;
        o.split_dns = split_dns(&root, self.all(DNS_PATH, DNS).ok().as_ref());
        o.links = links(&o, &portals, text(&root, "ConnectivityCheckUri"));
        if let Some(path) = o.links.wifi_device.as_ref().map(|d| &d.path)
            && let Some(ap) = o.devices.iter().find(|d| d.device.path == *path).and_then(|d| d.ap.as_ref())
        {
            o.paths.push(ap.clone());
        }
        // Keep NetworkManager first for watch_links. Avoid replacing the
        // signal subscriptions when the enumeration order alone changed.
        o.paths[1..].sort_unstable();
        o.paths.dedup();
        Ok(o)
    }

    fn device(&self, p: &str, props: &Props, source: Option<&Props>, aps: &mut HashMap<String, Props>, paths: &mut Vec<String>, portals: &mut HashMap<String, String>) -> ObservedDevice {
        let kind = match field::<u32>(props, "DeviceType") {
            Some(TYPE_ETHERNET) => Kind::Ethernet,
            Some(TYPE_WIFI) => Kind::Wifi,
            _ => Kind::Other,
        };
        let (state, reason) = field::<(u32, u32)>(props, "StateReason").unwrap_or_else(|| (field(props, "State").unwrap_or_default(), 0));
        let layer = match kind {
            Kind::Wifi => self.all(p, WIRELESS).unwrap_or_default(),
            Kind::Ethernet => self.all(p, WIRED).unwrap_or_default(),
            Kind::Other => Props::new(),
        };
        let interface = text(props, "Interface").unwrap_or_default();
        let driver = text(props, "Driver");
        let udi = text(props, "Udi");
        let physical = physical(kind, udi.as_deref(), driver.as_deref(), field(props, "Capabilities"));
        let legacy_mac = mac(&layer, "HwAddress");
        let current_mac = mac(props, "HwAddress").or_else(|| legacy_mac.clone());
        let permanent_mac = mac(&layer, "PermHwAddress");
        let ap = object(&layer, "ActiveAccessPoint");
        let point = ap.as_ref().map(|path| aps.entry(path.clone()).or_insert_with(|| self.all(path, AP).unwrap_or_default()));
        let ssid = point.as_deref().and_then(|point| ssid(point, "Ssid"));
        let strength = point.as_deref().and_then(|a| field::<u8>(a, "Strength")).map(|s| u32::from(s.min(100)));
        let active = object(props, "ActiveConnection");
        let flags = source.and_then(|s| field::<u32>(s, "StateFlags"));
        let profile = source.and_then(|s| object(s, "Connection"));
        let uuid = source.and_then(|s| text(s, "Uuid"));
        let connection = source.and_then(|s| text(s, "Id"));
        let applied = if active.is_some() && kind != Kind::Other { self.call::<_, (Settings, u64)>(p, DEVICE, "GetAppliedConnection", &(0u32,)).ok().map(|(s, _)| s) } else { None };
        let mut v4 = self.family(props, applied.as_ref(), false, paths);
        let mut v6 = self.family(props, applied.as_ref(), true, paths);
        if let Some(url) = self.lease(props, false, paths, &mut v4) {
            portals.insert(p.to_owned(), url);
        }
        self.lease(props, true, paths, &mut v6);
        let complex = active.is_some()
            && (source.is_none_or(|s| complex_active(s) || !active_device(s, p, kind))
                || flags.is_none()
                || current_mac.as_deref().zip(legacy_mac.as_deref()).is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
                || text(props, "IpInterface").is_some_and(|ip| ip != interface)
                || applied.as_ref().is_none_or(|s| complex_profile(s, kind, uuid.as_deref()))
                || v4.policy_routing == Some(true)
                || v6.policy_routing == Some(true));
        let speed = match kind {
            Kind::Wifi => field::<u32>(&layer, "Bitrate").map(|rate| rate / 1000),
            Kind::Ethernet => field(&layer, "Speed"),
            Kind::Other => None,
        }
        .filter(|s| *s > 0);
        let device = Device {
            path: p.to_owned(),
            interface,
            kind,
            state,
            reason,
            hw_address: permanent_mac.clone().or_else(|| current_mac.clone()).unwrap_or_default(),
            connection,
            addresses: v4.addresses.clone(),
            gateway: v4.gateway.clone(),
            dns: v4.dns.clone(),
            speed,
        };
        ObservedDevice {
            device,
            active,
            profile,
            uuid,
            current_mac,
            permanent_mac,
            udi,
            driver,
            physical,
            managed: field(props, "Managed"),
            flags,
            v4,
            v6,
            complex,
            ssid,
            ap,
            strength,
            last_scan: field(&layer, "LastScan"),
        }
    }

    fn family(&self, device: &Props, settings: Option<&Settings>, v6: bool, paths: &mut Vec<String>) -> Family {
        let profile = settings.and_then(|s| s.get(if v6 { "ipv6" } else { "ipv4" }));
        let mut family = Family { connectivity: connectivity(device, if v6 { "Ip6Connectivity" } else { "Ip4Connectivity" }), ..Family::default() };
        if let Some(ip) = profile {
            family.method = text(ip, "method");
            family.route_metric = field(ip, "route-metric");
            family.route_table = field(ip, "route-table");
            // NetworkManager leaves default-valued settings out of the applied map.
            let boolean = |key| if ip.contains_key(key) { field(ip, key) } else { Some(false) };
            family.ignore_auto_routes = boolean("ignore-auto-routes");
            family.never_default = boolean("never-default");
            let policy = family.route_table.is_some_and(non_main) || nonempty(ip, "routing-rules");
            family.policy_routing = Some(policy);
        }
        let Some(path) = field::<OwnedObjectPath>(device, if v6 { "Ip6Config" } else { "Ip4Config" }) else { return family };
        if path.as_str() == "/" {
            family.default = Some(false);
            family.routes_empty = true;
            family.addresses_known = true;
            family.gateway_known = true;
            family.dns_known = true;
            return family;
        }
        paths.push(path.to_string());
        let Ok(mut ip) = self.all(path.as_str(), if v6 { IP6 } else { IP4 }) else { return family };
        if let Some(rows) = take::<Rows>(&mut ip, "AddressData") {
            let count = rows.len();
            family.addresses = rows
                .iter()
                .filter_map(|row| {
                    let ip = address(row, "address", v6)?;
                    let prefix = prefix(row, v6)?;
                    Some(format!("{ip}/{prefix}"))
                })
                .collect();
            family.addresses_known = count == family.addresses.len();
        }
        if let Some(value) = field::<String>(&ip, "Gateway") {
            family.gateway = ip_address(&value, v6).filter(|a| !a.is_unspecified()).map(|a| a.to_string());
            family.gateway_known = value.is_empty() || family.gateway.is_some();
        }
        if let Some(rows) = take::<Rows>(&mut ip, "RouteData") {
            family.routes_empty = rows.is_empty();
            read_routes(&mut family, &rows, v6);
        }
        if let Some(rows) = take::<Rows>(&mut ip, "NameserverData") {
            family.dns = rows.iter().filter_map(|row| address(row, "address", v6).map(|a| a.to_string())).collect();
            family.dns_known = family.dns.len() == rows.len();
        } else if v6 {
            if let Some(addresses) = take::<Vec<Vec<u8>>>(&mut ip, "Nameservers") {
                let count = addresses.len();
                family.dns = addresses.into_iter().filter_map(|a| <[u8; 16]>::try_from(a).ok().map(|bytes| Ipv6Addr::from(bytes).to_string())).collect();
                family.dns_known = count == family.dns.len();
            }
        } else if let Some(addresses) = take::<Vec<u32>>(&mut ip, "Nameservers") {
            family.dns = addresses.into_iter().map(|a| Ipv4Addr::from(a.to_ne_bytes()).to_string()).collect();
            family.dns_known = true;
        }
        family
    }

    fn lease(&self, device: &Props, v6: bool, paths: &mut Vec<String>, family: &mut Family) -> Option<String> {
        let path = field::<OwnedObjectPath>(device, if v6 { "Dhcp6Config" } else { "Dhcp4Config" })?;
        if path.as_str() == "/" {
            family.dhcp = Some(false);
            return None;
        }
        paths.push(path.to_string());
        let mut reply = self.all(path.as_str(), if v6 { DHCP6 } else { DHCP4 }).ok()?;
        let options = take::<Props>(&mut reply, "Options")?;
        family.lease_address = address(&options, if v6 { "ip6_address" } else { "ip_address" }, v6).map(|a| a.to_string());
        if let Some(routers) = text(&options, "routers") {
            family.multiple_lease_routers = routers.split_ascii_whitespace().nth(1).is_some();
            family.lease_router = routers.split_ascii_whitespace().find_map(|s| ip_address(s, v6)).map(|a| a.to_string());
        }
        family.expiry = positive_seconds(&options, "expiry");
        if family.lease_address.is_some() || family.expiry.is_some() || positive_seconds(&options, "dhcp_lease_time").is_some() {
            family.dhcp = Some(true);
        }
        text(&options, "captive_portal").filter(|url| web_url(url))
    }

    fn networks(&self, snapshot: &Observation, aps: &mut HashMap<String, Props>) -> Result<Vec<Network>> {
        if !snapshot.devices.iter().any(|d| d.device.kind == Kind::Wifi) {
            return Ok(Vec::new());
        }
        let profiles: Vec<OwnedObjectPath> = self.call(SETTINGS_PATH, SETTINGS, "ListConnections", &()).unwrap_or_default();
        let mut saved = HashSet::new();
        for profile in profiles {
            if let Ok(settings) = self.call::<_, Settings>(profile.as_str(), CONNECTION, "GetSettings", &())
                && let Some(ssid) = settings.get("802-11-wireless").and_then(|wifi| ssid(wifi, "ssid"))
            {
                saved.insert(ssid);
            }
        }
        // If two radios have joined the same network, Disconnect must target
        // the one shown in the header, even when the other signal is stronger.
        let preferred = snapshot.links.wifi_device.as_ref().map(|d| d.path.as_str());
        let rank = |active: bool, device: &str, strength: u8| (active, active && preferred == Some(device), strength);
        let mut found = HashMap::<String, Network>::new();
        for wifi in snapshot.devices.iter().filter(|d| d.device.kind == Kind::Wifi) {
            let points: Vec<OwnedObjectPath> = self.call(&wifi.device.path, WIRELESS, "GetAllAccessPoints", &())?;
            for path in points {
                let p = path.as_str();
                let props = aps.entry(p.to_owned()).or_insert_with(|| self.all(p, AP).unwrap_or_default());
                let Some(ssid) = ssid(props, "Ssid") else { continue };
                let strength = field::<u8>(props, "Strength").unwrap_or_default().min(100);
                let active = wifi.ap.as_deref() == Some(p);
                if found.get(&ssid).is_some_and(|n| rank(n.active, &n.device, n.strength) >= rank(active, &wifi.device.path, strength)) {
                    continue;
                }
                let (Some(flags), Some(wpa), Some(rsn)) = (field::<u32>(props, "Flags"), field::<u32>(props, "WpaFlags"), field::<u32>(props, "RsnFlags")) else {
                    // A disappearing AP should never appear as an open network.
                    continue;
                };
                let key_mgmt = key_mgmt(wpa, rsn);
                found.insert(
                    ssid.clone(),
                    Network {
                        known: saved.contains(&ssid),
                        ssid,
                        strength,
                        active,
                        device: wifi.device.path.clone(),
                        ap: p.to_owned(),
                        key_mgmt,
                        secure: (flags & 1 != 0 || wpa != 0 || rsn != 0) && key_mgmt != "owe",
                        enterprise: (wpa | rsn) & 0x200 != 0,
                    },
                );
            }
        }
        let mut networks: Vec<_> = found.into_values().collect();
        networks.sort_by(|a, b| b.active.cmp(&a.active).then(b.strength.cmp(&a.strength)).then_with(|| a.ssid.to_lowercase().cmp(&b.ssid.to_lowercase())).then_with(|| a.ssid.cmp(&b.ssid)));
        Ok(networks)
    }
}

fn field<T: TryFrom<OwnedValue>>(props: &Props, key: &str) -> Option<T> {
    T::try_from(props.get(key)?.clone()).ok()
}

fn take<T: TryFrom<OwnedValue>>(props: &mut Props, key: &str) -> Option<T> {
    T::try_from(props.remove(key)?).ok()
}

fn text(props: &Props, key: &str) -> Option<String> {
    field::<String>(props, key).filter(|s| !s.is_empty())
}

fn object(props: &Props, key: &str) -> Option<String> {
    field::<OwnedObjectPath>(props, key).filter(|p| p.as_str() != "/").map(|p| p.to_string())
}

fn connectivity(props: &Props, key: &str) -> Option<u32> {
    field::<u32>(props, key).filter(|n| (1..=4).contains(n))
}

fn ip_address(value: &str, v6: bool) -> Option<IpAddr> {
    value.parse::<IpAddr>().ok().filter(|ip| ip.is_ipv6() == v6)
}

fn address(props: &Props, key: &str, v6: bool) -> Option<IpAddr> {
    ip_address(&text(props, key)?, v6)
}

fn prefix(props: &Props, v6: bool) -> Option<u32> {
    field::<u32>(props, "prefix").filter(|p| *p <= if v6 { 128 } else { 32 })
}

fn positive_seconds(props: &Props, key: &str) -> Option<i64> {
    text(props, key)
        .and_then(|s| s.parse().ok())
        .or_else(|| field::<u32>(props, key).map(i64::from))
        .or_else(|| field::<u64>(props, key).and_then(|n| i64::try_from(n).ok()))
        .or_else(|| field::<i64>(props, key))
        .filter(|n| *n > 0)
}

fn non_main(table: u32) -> bool {
    !matches!(table, 0 | 254)
}

fn nonempty(props: &Props, key: &str) -> bool {
    props.get(key).is_some_and(|v| !matches!(&**v, Value::Array(a) if a.inner().is_empty()))
}

fn read_routes(family: &mut Family, routes: &[Props], v6: bool) {
    let (mut found, mut complete, mut metrics) = (false, true, true);
    for route in routes {
        let table = field::<u32>(route, "table");
        if route.contains_key("table") && table.is_none() {
            complete = false;
            family.policy_routing = Some(true);
            continue;
        }
        if table.is_some_and(non_main) {
            family.policy_routing = Some(true);
            continue;
        }
        let (Some(dest), Some(mask)) = (address(route, "dest", v6), prefix(route, v6)) else {
            complete = false;
            continue;
        };
        if mask != 0 {
            continue;
        }
        if !dest.is_unspecified() || text(route, "type").is_some_and(|t| t != "unicast") {
            complete = false;
            family.policy_routing = Some(true);
            continue;
        }
        found = true;
        if let Some(metric) = field::<u32>(route, "metric") {
            family.metric = Some(family.metric.map_or(metric, |old| old.min(metric)));
        } else {
            metrics = false;
        }
    }
    family.default = (found || complete).then_some(found);
    if !metrics || !complete {
        family.metric = None;
    }
}

fn mac(props: &Props, key: &str) -> Option<String> {
    let s = text(props, key)?;
    let mut octets = s.split(':');
    let mut bytes = [0; 6];
    for byte in &mut bytes {
        let part = octets.next()?;
        if part.len() != 2 || !part.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    (octets.next().is_none() && bytes != [0; 6] && bytes[0] & 1 == 0).then_some(s)
}

fn physical(kind: Kind, udi: Option<&str>, driver: Option<&str>, caps: Option<u32>) -> Option<bool> {
    // NM_DEVICE_CAP_IS_SOFTWARE. A VM's NIC can also look like an ordinary
    // Ethernet device, so a known virtual driver takes precedence.
    if kind == Kind::Other
        || caps.is_some_and(|c| c & 4 != 0)
        || udi.is_some_and(|u| u.starts_with("/sys/devices/virtual/") || u.contains("/virtio"))
        || matches!(driver, Some("veth" | "tun" | "tap" | "virtio_net" | "vmxnet3" | "hv_netvsc" | "xen_netfront" | "dummy" | "macvlan"))
    {
        return Some(false);
    }
    (caps.is_some() && driver.is_some() && udi?.starts_with("/sys/devices/")).then_some(true)
}

// Both ends must agree. A primary type, one member of a bridge or a
// previous occupant of this path cannot identify the current device.
fn active_device(active: &Props, device: &str, kind: Kind) -> bool {
    let kind_matches = match text(active, "Type").as_deref() {
        Some("802-3-ethernet") => kind == Kind::Ethernet,
        Some("802-11-wireless") => kind == Kind::Wifi,
        Some(_) => kind == Kind::Other,
        None => true,
    };
    kind_matches
        && field::<u32>(active, "State").is_none_or(|s| s == 2)
        && field::<Vec<OwnedObjectPath>>(active, "Devices").is_some_and(|paths| matches!(paths.as_slice(), [path] if path.as_str() == device))
}

fn complex_active(active: &Props) -> bool {
    match text(active, "Type").as_deref() {
        Some("loopback") => false,
        Some("802-3-ethernet" | "802-11-wireless") => {
            field::<bool>(active, "Vpn") == Some(true)
                || field::<u32>(active, "StateFlags").is_some_and(|flags| flags & EXTERNAL != 0)
                || object(active, "Controller").is_some()
                || object(active, "Master").is_some()
        }
        _ => true,
    }
}

fn complex_profile(settings: &Settings, kind: Kind, uuid: Option<&str>) -> bool {
    let Some(connection) = settings.get("connection") else { return true };
    let expected = match kind {
        Kind::Ethernet => "802-3-ethernet",
        Kind::Wifi => "802-11-wireless",
        Kind::Other => return true,
    };
    if text(connection, "type").as_deref() != Some(expected)
        || text(connection, "uuid").as_deref() != uuid
        || ["controller", "master", "port-type", "slave-type"].iter().any(|key| text(connection, key).is_some())
    {
        return true;
    }
    ["ipv4", "ipv6"].iter().filter_map(|group| settings.get(*group)).any(|ip| {
        let method = text(ip, "method");
        method.as_deref() == Some("shared")
            || nonempty(ip, "route-data")
            || nonempty(ip, "routes")
            || (method.as_deref() == Some("auto") && (nonempty(ip, "address-data") || nonempty(ip, "addresses") || text(ip, "gateway").is_some()))
    })
}

/// A per-link server list cannot establish how a VPN or a split resolver
/// routes a name. Keep a missing or unmanaged resolver unknown.
fn split_dns(root: &Props, dns: Option<&Props>) -> Option<bool> {
    let dns = dns?;
    if matches!(text(dns, "Mode").as_deref(), Some("none")) || matches!(text(dns, "RcManager").as_deref(), Some("unmanaged")) {
        return None;
    }
    if let Some(global) = field::<Props>(root, "GlobalDnsConfiguration")
        && !global.is_empty()
    {
        return None;
    }
    let entries = field::<Rows>(dns, "Configuration")?;
    let mut interfaces = HashSet::new();
    let mut domains = false;
    for entry in entries {
        if field::<bool>(&entry, "vpn") == Some(true) || field::<i32>(&entry, "priority").is_some_and(|n| n < 0) {
            return Some(true);
        }
        if let Some(interface) = text(&entry, "interface") {
            interfaces.insert(interface);
        }
        if let Some(names) = field::<Vec<String>>(&entry, "domains") {
            if names.iter().any(|d| d.starts_with('~')) {
                return Some(true);
            }
            domains |= !names.is_empty();
        }
    }
    Some(domains && interfaces.len() > 1)
}

fn ssid(props: &Props, key: &str) -> Option<String> {
    let bytes = field::<Vec<u8>>(props, key)?;
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn web_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn links(o: &Observation, portals: &HashMap<String, String>, check: Option<String>) -> Links {
    let primary = o.primary_device.as_ref().and_then(|p| o.devices.iter().find(|d| &d.device.path == p));
    let connected = |kind| primary.filter(|d| d.device.kind == kind).or_else(|| o.devices.iter().find(|d| d.device.kind == kind && d.device.connected()));
    let wifi = connected(Kind::Wifi).or_else(|| o.devices.iter().find(|d| d.device.kind == Kind::Wifi));
    let mut links = Links {
        primary: primary.map(|p| p.device.kind).filter(|k| *k != Kind::Other),
        wired: connected(Kind::Ethernet).map(|d| d.device.clone()),
        wifi_device: wifi.map(|d| d.device.clone()),
        wifi: wifi.map(|d| Wifi { ssid: d.ssid.clone(), strength: d.strength.unwrap_or_default() }),
        joined: o.devices.iter().filter_map(|d| Some((d.device.interface.clone(), d.ssid.clone()?))).collect(),
        ..Links::default()
    };
    if o.connectivity == Some(CONNECTIVITY_PORTAL) {
        let behind = |d: &&ObservedDevice| d.device.kind != Kind::Other && d.device.connected() && d.behind_portal();
        if let Some(link) = primary.filter(behind).or_else(|| o.devices.iter().find(behind)).or(primary.filter(|d| d.device.kind != Kind::Other)) {
            let d = &link.device;
            let named = portals.get(&d.path);
            links.portal = Some(Portal {
                network: link.ssid.clone().or_else(|| d.connection.clone()).unwrap_or_else(|| d.interface.clone()),
                device: d.path.clone(),
                named: named.is_some(),
                url: named.cloned().or_else(|| check.filter(|uri| web_url(uri))).unwrap_or_else(|| FEDORA_CHECK.to_owned()),
            });
        }
    }
    links
}

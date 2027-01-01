//! Restore the routes of a managed Ethernet link that kept its DHCP
//! address and lease but lost both the subnet route and the default route.
//! These blocking D-Bus calls belong on a worker.

use std::net::Ipv4Addr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{ACTIVE, DEST, DEVICE, DHCP4, EXTERNAL, HashMap, IP4, NM, NM_PATH, OwnedObjectPath, OwnedValue, Result, Settings, TYPE_ETHERNET, WIRED, bus};

type Properties = HashMap<String, OwnedValue>;

/// A snapshot for one activation. Never keep the applied settings or
/// use the settings from a previous observation for a repair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub device: String,
    pub interface: String,
    bus: String,
    owner: String,
    active: String,
    profile: String,
    uuid: String,
    version: u64,
    ip4: String,
    dhcp: String,
    lease: Lease,
}

impl Candidate {
    /// The router advertised in the lease, while Gateway is empty.
    pub fn router(&self) -> Ipv4Addr {
        self.lease.router
    }

    /// A dock can come back with the same device path and a different
    /// activation or lease between the panel's read and the repair check.
    pub fn matches(&self, current: &super::observed::ObservedDevice) -> bool {
        current.device.path == self.device
            && current.device.interface == self.interface
            && current.active.as_deref() == Some(self.active.as_str())
            && current.profile.as_deref() == Some(self.profile.as_str())
            && current.uuid.as_deref() == Some(self.uuid.as_str())
            && current.v4.lease_address.as_deref().and_then(|a| a.parse::<Ipv4Addr>().ok()) == Some(self.lease.address)
            && current.v4.lease_router.as_deref().and_then(|r| r.parse::<Ipv4Addr>().ok()) == Some(self.lease.router)
    }

    fn eligible(&self, health: &super::health::Health) -> bool {
        use super::health::Issue;
        let Some(current) = health.device(&self.device) else { return false };
        // Doctor also stays quiet when it cannot identify a physical
        // link. That silence alone cannot justify changing the route.
        self.matches(current)
            && super::health::physical(current)
            && health.devices.iter().all(|d| d.active.is_none() || d.device.kind == super::Kind::Other || !d.complex)
            && (!health.complex || health.external_tunnels_only && self.separate_tunnels(health))
            && current.v4.gateway_known
            && current.v4.default == Some(false)
            && current.v4.gateway.is_none()
            && !current.behind_portal()
            && health.problem(&self.device).is_none_or(|p| matches!(p.issue, Issue::MissingRoute | Issue::RepeatedLoss))
    }

    fn separate_tunnels(&self, health: &super::health::Health) -> bool {
        health.devices.iter().filter(|d| d.device.kind == super::Kind::Other && d.active.is_some()).all(|d| {
            d.v4.addresses.iter().all(|network| {
                let Some((ip, prefix)) = network.split_once('/') else { return false };
                let (Ok(ip), Ok(prefix @ 1..=32)) = (ip.parse::<Ipv4Addr>(), prefix.parse::<u32>()) else { return false };
                let mask = u32::MAX << (32 - prefix.min(self.lease.prefix));
                u32::from(ip) & mask != u32::from(self.lease.address) & mask
            })
        })
    }

    pub(super) fn same_activation(&self, other: &Self) -> bool {
        self.bus == other.bus
            && self.owner == other.owner
            && self.device == other.device
            && self.interface == other.interface
            && self.active == other.active
            && self.profile == other.profile
            && self.uuid == other.uuid
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// NetworkManager accepted the request. Check the routes again.
    Submitted,
    /// The link changed or recovered before the request.
    Obsolete,
    /// NetworkManager cannot apply the change with the permissions or flags required.
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Lease {
    address: Ipv4Addr,
    prefix: u32,
    router: Ipv4Addr,
    expiry: u64,
    server: Option<Ipv4Addr>,
}

fn text<'a>(values: &'a Properties, key: &str) -> Option<&'a str> {
    <&str>::try_from(values.get(key)?).ok()
}

fn take<T: TryFrom<OwnedValue>>(values: &mut Properties, key: &str) -> Result<T>
where
    T::Error: Into<zbus::Error>,
{
    let value = values.remove(key).ok_or_else(|| zbus::Error::Failure(format!("NetworkManager omitted {key}.")))?;
    T::try_from(value).map_err(Into::into)
}

fn lease(addresses: &[Properties], options: &Properties) -> Option<Lease> {
    let [present] = addresses else { return None };
    let address: Ipv4Addr = text(options, "ip_address")?.parse().ok()?;
    let prefix = u32::try_from(present.get("prefix")?).ok()?;
    if text(present, "address")?.parse::<Ipv4Addr>().ok()? != address || !(1..=30).contains(&prefix) {
        return None;
    }
    // A classless route option can supersede the routers option (RFC 3442).
    if ["rfc3442_classless_static_routes", "ms_classless_static_routes", "classless_static_routes", "static_routes"].iter().any(|k| options.contains_key(*k)) {
        return None;
    }
    let router: Ipv4Addr = text(options, "routers")?.trim().parse().ok()?;
    let mask = u32::MAX << (32 - prefix);
    let subnet = u32::from(address) & mask;
    let host = |ip: Ipv4Addr| {
        let n = u32::from(ip);
        !matches!(ip.octets()[0], 0 | 127 | 224..=255) && !ip.is_link_local() && n & mask == subnet && n != subnet && n != (subnet | !mask)
    };
    if !host(address) || !host(router) || address == router || text(options, "subnet_mask")?.parse::<Ipv4Addr>().ok()? != Ipv4Addr::from(mask) {
        return None;
    }
    let expiry = match options.get("expiry") {
        Some(v) => <&str>::try_from(v).ok()?.parse().ok()?,
        None if text(options, "dhcp_lease_time") == Some("4294967295") => u64::MAX,
        None => return None,
    };
    if expiry <= SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() {
        return None;
    }
    let server = match options.get("dhcp_server_identifier") {
        Some(v) => Some(<&str>::try_from(v).ok()?.parse().ok()?),
        None => None,
    };
    Some(Lease { address, prefix, router, expiry, server })
}

fn automatic_ipv4(settings: &Settings, uuid: &str, interface: &str) -> bool {
    let (Some(connection), Some(ip)) = (settings.get("connection"), settings.get("ipv4")) else { return false };
    text(connection, "type") == Some("802-3-ethernet")
        && text(connection, "uuid") == Some(uuid)
        && (!connection.contains_key("interface-name") || text(connection, "interface-name") == Some(interface))
        && ["controller", "master", "port-type", "slave-type"].iter().all(|k| !connection.contains_key(*k))
        && text(ip, "method") == Some("auto")
        && ["never-default", "ignore-auto-routes"].iter().all(|k| ip.get(*k).is_none_or(|v| matches!(bool::try_from(v), Ok(false))))
        && ip.get("route-table").is_none_or(|v| matches!(u32::try_from(v), Ok(0 | 254)))
        && (!ip.contains_key("gateway") || text(ip, "gateway") == Some(""))
        && ["addresses", "address-data", "routes", "route-data", "routing-rules"].iter().all(|k| ip.get(*k).is_none_or(|v| <&zvariant::Array>::try_from(v).is_ok_and(|a| a.is_empty())))
}

struct Manager {
    conn: zbus::blocking::Connection,
    owner: String,
}

fn owner(conn: &zbus::blocking::Connection) -> Result<String> {
    bus::call(conn, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "GetNameOwner", &(DEST,))
}

impl Manager {
    fn open(timeout: Duration) -> Result<Self> {
        use zbus::blocking::connection::Builder;
        let address = std::env::var_os("OLO_NM_BUS");
        let builder = match address.as_deref() {
            Some(value) => Builder::address(value.to_str().ok_or_else(|| zbus::Error::Failure("Invalid OLO_NM_BUS address.".into()))?)?,
            None => Builder::system()?,
        };
        let conn = builder.method_timeout(timeout).build()?;
        let owner = owner(&conn)?;
        Ok(Self { conn, owner })
    }

    fn devices(&self) -> Result<Vec<OwnedObjectPath>> {
        bus::call(&self.conn, &self.owner, NM_PATH, NM, "GetDevices", &())
    }

    fn properties(&self, path: &str, interface: &str) -> Result<Properties> {
        bus::call(&self.conn, &self.owner, path, "org.freedesktop.DBus.Properties", "GetAll", &(interface,))
    }

    fn inspect(&self, path: &str) -> Result<Option<(Candidate, Settings)>> {
        let mut device = self.properties(path, DEVICE)?;
        if take::<u32>(&mut device, "DeviceType")? != TYPE_ETHERNET || take::<u32>(&mut device, "State")? != 100 || !take::<bool>(&mut device, "Managed")? {
            return Ok(None);
        }
        let (state, reason) = take::<(u32, u32)>(&mut device, "StateReason")?;
        let interface: String = take(&mut device, "Interface")?;
        const DUPLICATE_ADDRESS: u32 = 64;
        if state != 100 || reason == DUPLICATE_ADDRESS || interface.is_empty() || text(&device, "IpInterface") != Some(interface.as_str()) {
            return Ok(None);
        }
        let active: OwnedObjectPath = take(&mut device, "ActiveConnection")?;
        let ip4: OwnedObjectPath = take(&mut device, "Ip4Config")?;
        let dhcp: OwnedObjectPath = take(&mut device, "Dhcp4Config")?;
        if [active.as_str(), ip4.as_str(), dhcp.as_str()].contains(&"/") {
            return Ok(None);
        }
        let mut ip = self.properties(ip4.as_str(), IP4)?;
        if text(&ip, "Gateway") != Some("") || !take::<Vec<Properties>>(&mut ip, "RouteData")?.is_empty() || !bus::property::<bool>(&self.conn, &self.owner, path, WIRED, "Carrier")? {
            return Ok(None);
        }
        let addresses: Vec<Properties> = take(&mut ip, "AddressData")?;
        let options: Properties = bus::property(&self.conn, &self.owner, dhcp.as_str(), DHCP4, "Options")?;
        let Some(lease) = lease(&addresses, &options) else { return Ok(None) };
        let mut connection = self.properties(active.as_str(), ACTIVE)?;
        let devices: Vec<OwnedObjectPath> = take(&mut connection, "Devices")?;
        let flags: u32 = take(&mut connection, "StateFlags")?;
        let uuid: String = take(&mut connection, "Uuid")?;
        let profile: OwnedObjectPath = take(&mut connection, "Connection")?;
        // Active.Default can remain true long after the routes vanish.
        const READY: u32 = 0x4 | 0x8; // NM_ACTIVATION_STATE_FLAG_LAYER2_READY and IP4_READY
        const CONTROLLER_OR_PORT: u32 = 0x1 | 0x2 | 0x20;
        if flags & (READY | EXTERNAL | CONTROLLER_OR_PORT) != READY
            || take::<u32>(&mut connection, "State")? != 2
            || text(&connection, "Type") != Some("802-3-ethernet")
            || !matches!(devices.as_slice(), [d] if d.as_str() == path)
            || profile.as_str() == "/"
            || uuid.is_empty()
        {
            return Ok(None);
        }
        let (settings, version): (Settings, u64) = bus::call(&self.conn, &self.owner, path, DEVICE, "GetAppliedConnection", &(0u32,))?;
        if version == 0 || !automatic_ipv4(&settings, &uuid, &interface) {
            return Ok(None);
        }
        let candidate = Candidate {
            device: path.into(),
            interface,
            bus: self.conn.server_guid().into(),
            owner: self.owner.clone(),
            active: active.to_string(),
            profile: profile.to_string(),
            uuid,
            version,
            ip4: ip4.to_string(),
            dhcp: dhcp.to_string(),
            lease,
        };
        Ok(Some((candidate, settings)))
    }

    // A second adapter may answer for an address it hasn't been assigned.
    // Ask Doctor about this activation too, even when StateReason is clear.
    fn health(&self) -> Result<super::health::Health> {
        let scan = super::observed::read(&self.conn)?;
        if scan.owner.as_deref() != Some(self.owner.as_str()) {
            return Err(zbus::Error::Failure(super::observed::MANAGER_CHANGED.into()));
        }
        super::health::for_route_repair(scan).ok_or_else(|| zbus::Error::Failure("NetworkManager history is still being read.".into()))
    }

    fn conflicts(&self, devices: &[OwnedObjectPath], target: &Candidate) -> Result<bool> {
        for peer in devices.iter().filter(|p| p.as_str() != target.device) {
            let ip4: OwnedObjectPath = bus::property(&self.conn, &self.owner, peer.as_str(), DEVICE, "Ip4Config")?;
            if ip4.as_str() == "/" {
                continue;
            }
            let addresses: Vec<Properties> = bus::property(&self.conn, &self.owner, ip4.as_str(), IP4, "AddressData")?;
            for row in addresses {
                let address = text(&row, "address").and_then(|v| v.parse::<Ipv4Addr>().ok());
                if address.is_none_or(|ip| ip == target.lease.address || ip == target.lease.router) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Inspect every Ethernet link even when another adapter has a working default route.
pub fn candidates() -> Result<Vec<Candidate>> {
    find(None)
}

/// Preferences has already read the same links and Doctor findings.
pub fn for_panel(health: &super::health::Health) -> Result<Vec<Candidate>> {
    find(Some(health))
}

fn find(health: Option<&super::health::Health>) -> Result<Vec<Candidate>> {
    let nm = Manager::open(bus::ANSWER)?;
    let devices = nm.devices()?;
    let mut found = Vec::new();
    for device in &devices {
        if let Some((candidate, _)) = nm.inspect(device.as_str())?
            && !nm.conflicts(&devices, &candidate)?
        {
            found.push(candidate);
        }
    }
    if !found.is_empty() {
        let fresh;
        let current = match health {
            Some(health) => health,
            None => {
                fresh = nm.health()?;
                &fresh
            }
        };
        found.retain(|candidate| candidate.eligible(current));
    }
    Ok(found)
}

/// Run on a worker. An automatic repair must already have permission.
/// NetworkManager checks the applied version again after authorization.
pub fn attempt(candidate: &Candidate, automatic: bool) -> Result<Outcome> {
    match reapply(candidate, automatic) {
        Err(zbus::Error::MethodError(name, ..))
            if matches!(
                name.as_str(),
                "org.freedesktop.NetworkManager.Device.VersionIdMismatch"
                    | "org.freedesktop.NetworkManager.Device.NotActive"
                    | "org.freedesktop.DBus.Error.UnknownObject"
                    | "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
            ) =>
        {
            Ok(Outcome::Obsolete)
        }
        Err(zbus::Error::MethodError(name, ..))
            if matches!(
                name.as_str(),
                "org.freedesktop.NetworkManager.PermissionDenied"
                    | "org.freedesktop.NetworkManager.Device.NotAllowed"
                    | "org.freedesktop.DBus.Error.AccessDenied"
                    | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
                    | "org.freedesktop.PolicyKit1.Error.NotAuthorized"
            ) =>
        {
            Ok(Outcome::Blocked)
        }
        result => result,
    }
}

fn reapply(candidate: &Candidate, automatic: bool) -> Result<Outcome> {
    let nm = Manager::open(if automatic { bus::ANSWER } else { Duration::from_secs(90) })?;
    if nm.conn.server_guid() != candidate.bus || nm.owner != candidate.owner {
        return Ok(Outcome::Obsolete);
    }
    let version: String = bus::property(&nm.conn, &nm.owner, NM_PATH, NM, "Version")?;
    let mut numbers = version.split('.').map(|part| part.parse::<u32>().ok());
    let release = numbers.next().flatten().zip(numbers.next().flatten());
    if release.is_none_or(|v| v < (1, 42)) {
        // Earlier daemons cannot keep addresses and routes added by other services.
        return Ok(Outcome::Blocked);
    }
    let permissions: HashMap<String, String> = bus::call(&nm.conn, &nm.owner, NM_PATH, NM, "GetPermissions", &())?;
    match permissions.get("org.freedesktop.NetworkManager.network-control").map(String::as_str) {
        Some("yes") => {}
        Some("auth") if !automatic => {}
        _ => return Ok(Outcome::Blocked),
    }
    let devices = nm.devices()?;
    if !devices.iter().any(|d| d.as_str() == candidate.device) {
        return Ok(Outcome::Obsolete);
    }
    // A peer can lose its IP configuration between GetDevices and
    // AddressData. Retry the read before touching the unchanged cable.
    let conflict = nm.conflicts(&devices, candidate).map_err(|e| match &e {
        zbus::Error::MethodError(name, ..) if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject" => zbus::Error::Failure(format!("Another adapter changed during the address check. {e}")),
        _ => e,
    })?;
    if conflict || !candidate.eligible(&nm.health()?) {
        return Ok(Outcome::Obsolete);
    }
    let Some((current, settings)) = nm.inspect(&candidate.device)? else { return Ok(Outcome::Obsolete) };
    if &current != candidate || owner(&nm.conn)? != nm.owner {
        return Ok(Outcome::Obsolete);
    }
    // An empty dictionary asks for the saved profile, including any
    // pending edits. Send the exact applied settings to this daemon only.
    const PRESERVE_EXTERNAL_IP: u32 = 1;
    bus::call::<_, ()>(&nm.conn, &nm.owner, &current.device, DEVICE, "Reapply", &(settings, current.version, PRESERVE_EXTERNAL_IP))?;
    Ok(Outcome::Submitted)
}

#[cfg(test)]
pub(super) fn fixture(device: &str, active: &str, version: u64) -> Candidate {
    Candidate {
        device: device.into(),
        interface: device.into(),
        bus: "test".into(),
        owner: ":1.1".into(),
        active: active.into(),
        profile: "/profile".into(),
        uuid: "test".into(),
        version,
        ip4: "/ip".into(),
        dhcp: "/dhcp".into(),
        lease: Lease { address: Ipv4Addr::new(192, 0, 2, 2), prefix: 24, router: Ipv4Addr::new(192, 0, 2, 1), expiry: u64::MAX, server: None },
    }
}

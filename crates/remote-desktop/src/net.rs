//! The networks this computer is on, as Listen On names them, and their
//! addresses: Tailscale by its interface or its address ranges, Wi-Fi by
//! the network's name (from NetworkManager), Ethernet for any wired
//! link. Other links (bridges, containers' links, other VPNs) are none of
//! these, and Remote Desktop never answers on them.

use std::{
    collections::BTreeMap,
    ffi::CStr,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
};

use olo_protocol::remote_desktop::Network;

/// Whether `ip` is in Tailscale's ranges (100.64.0.0/10, the shared
/// address space it takes its IPv4 addresses from, and fd7a:115c:a1e0::/48).
pub fn tailscale_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// An address that can't be listened on from another device: loopback,
/// unspecified, or IPv6's link-local (which needs a scope).
fn reachable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_unspecified() || v4.is_link_local()),
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80),
    }
}

/// The network `interface` is, with the Wi-Fi network's name where
/// NetworkManager gave it (`wifi`: each adapter's interface and the name
/// of the network it joined).
fn classify(interface: &str, ip: IpAddr, wifi: &[(String, String)], sys: &Path) -> Option<Network> {
    if interface.starts_with("tailscale") || tailscale_address(ip) {
        return Some(Network::Tailscale);
    }
    let dev = sys.join(interface);
    if dev.join("wireless").exists() || dev.join("phy80211").exists() {
        // (A Wi-Fi network is known by its name; without it, it can't be
        // ticked, so nothing answers on it.)
        return wifi.iter().find(|(i, _)| i == interface).map(|(_, ssid)| Network::Wifi { ssid: ssid.clone() });
    }
    // A wired adapter: Ethernet's type, and a device behind it (bridges,
    // veth pairs and tunnels have none).
    let ether = std::fs::read_to_string(dev.join("type")).is_ok_and(|t| t.trim() == "1");
    (ether && dev.join("device").exists()).then_some(Network::Ethernet)
}

/// Every network the computer is on now, each with its addresses, from
/// the kernel's list of addresses (`getifaddrs`): only links that are up
/// and running.
pub fn present(wifi: &[(String, String)]) -> BTreeMap<Network, Vec<IpAddr>> {
    let mut out: BTreeMap<Network, Vec<IpAddr>> = BTreeMap::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return out;
    }
    let sys = Path::new("/sys/class/net");
    let mut at = list;
    while !at.is_null() {
        // SAFETY: a node of the list getifaddrs made, until freed.
        let a = unsafe { &*at };
        at = a.ifa_next;
        let flags = a.ifa_flags as libc::c_int;
        if a.ifa_addr.is_null() || flags & libc::IFF_UP == 0 || flags & libc::IFF_RUNNING == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        // SAFETY: ifa_addr is non-null, its family says which kind.
        let ip = match i32::from(unsafe { (*a.ifa_addr).sa_family }) {
            libc::AF_INET => {
                // SAFETY: an AF_INET address is a sockaddr_in.
                let sin = unsafe { &*a.ifa_addr.cast::<libc::sockaddr_in>() };
                IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
            }
            libc::AF_INET6 => {
                // SAFETY: an AF_INET6 address is a sockaddr_in6.
                let sin6 = unsafe { &*a.ifa_addr.cast::<libc::sockaddr_in6>() };
                IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
            }
            _ => continue,
        };
        if !reachable(ip) {
            continue;
        }
        // SAFETY: the interface's name, NUL-terminated.
        let name = unsafe { CStr::from_ptr(a.ifa_name) }.to_string_lossy();
        if let Some(network) = classify(&name, ip, wifi, sys) {
            let addresses = out.entry(network).or_default();
            if !addresses.contains(&ip) {
                addresses.push(ip);
            }
        }
    }
    // SAFETY: the list getifaddrs made, freed once.
    unsafe { libc::freeifaddrs(list) };
    for addresses in out.values_mut() {
        // IPv4 first: the address people read and type.
        addresses.sort_by_key(|ip| (ip.is_ipv6(), *ip));
    }
    out
}

pub use olo_kit_base::remote_desktop::network as label;

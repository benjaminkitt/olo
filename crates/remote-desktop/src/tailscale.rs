//! Names from Tailscale's local API, asked over its Unix socket (mode
//! 0666, which any user may ask `status` and `whois`), in Rust: Olo starts
//! no `tailscale` program. A device's name is what Tailscale knows it
//! by, never the name an RDP client claims for itself.

use std::{
    io::{Read as _, Write as _},
    net::SocketAddr,
    os::unix::net::UnixStream,
    time::Duration,
};

/// Where tailscaled listens (Fedora's and the upstream packages' path,
/// then the older one).
const SOCKETS: [&str; 2] = ["/run/tailscale/tailscaled.sock", "/var/run/tailscale/tailscaled.sock"];

/// One GET of the local API, its JSON body. None when tailscaled isn't
/// there, doesn't answer within two seconds, or answers anything but 200.
fn get(path: &str) -> Option<serde_json::Value> {
    let mut s = SOCKETS.iter().find_map(|p| UnixStream::connect(p).ok())?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    // (tailscaled answers only a request for its own host name.)
    write!(s, "GET {path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n").ok()?;
    let mut reply = Vec::new();
    s.take(1 << 20).read_to_end(&mut reply).ok()?;
    let split = reply.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&reply[..split]).ok()?;
    head.lines().next().filter(|status| status.split_whitespace().nth(1) == Some("200"))?;
    serde_json::from_slice(&reply[split + 4..]).ok()
}

/// The name Tailscale gives the device at `peer`.
pub fn whois(peer: SocketAddr) -> Option<String> {
    let reply = get(&format!("/localapi/v0/whois?addr={peer}"))?;
    let node = &reply["Node"];
    let name = node["ComputedName"].as_str().filter(|n| !n.is_empty()).map(str::to_owned);
    name.or_else(|| node["Name"].as_str().and_then(|n| n.split('.').next()).filter(|n| !n.is_empty()).map(str::to_owned))
}

/// This computer's name on Tailscale ("studio.tail1a2b.ts.net"), which a
/// device connects to.
pub fn own_name() -> Option<String> {
    let reply = get("/localapi/v0/status")?;
    reply["Self"]["DNSName"].as_str().map(|n| n.trim_end_matches('.').to_owned()).filter(|n| !n.is_empty())
}

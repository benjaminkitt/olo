//! Gather bounded local evidence on the same worker as the D-Bus read.

use super::*;
use std::io::{BufRead as _, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;

pub(super) fn private_desktop_without_fixture() -> bool {
    let private = std::env::var_os("OLO_HEADLESS_RENDERER").is_some_and(|s| s == "software") || std::env::var_os("OLO_TEST_DESKTOP").is_some();
    private && std::env::var_os("OLO_NM_BUS").is_none_or(|a| a.is_empty())
}

pub(super) fn fixture() -> Option<PathBuf> {
    let root = crate::netconf::root();
    (root.is_absolute() && root != Path::new("/") && std::env::var_os("OLO_NM_BUS").is_some_and(|a| !a.is_empty())).then_some(root)
}

pub(super) fn file(path: &Path) -> Option<std::fs::File> {
    let f = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW).open(path).ok()?;
    f.metadata().ok()?.is_file().then_some(f)
}

pub(super) fn small(path: &Path) -> Option<String> {
    let mut s = String::new();
    file(path)?.take(129).read_to_string(&mut s).ok()?;
    (s.len() <= 128).then(|| s.trim().to_owned())
}

fn arp(root: &Path, interface: &str) -> [Option<u8>; 2] {
    let base = root.join("proc/sys/net/ipv4/conf").join(interface);
    ["arp_ignore", "arp_announce"].map(|key| small(&base.join(key))?.parse::<u8>().ok())
}

fn endpoint(root: &Path, global: [Option<u8>; 2], d: &ObservedDevice) -> Option<Endpoint> {
    let interface = &d.device.interface;
    if interface.is_empty() || interface.len() >= libc::IFNAMSIZ || interface.contains('/') || matches!(interface.as_str(), "." | ".." | "all" | "default") {
        return None;
    }
    let device = root.join("sys/class/net").join(interface);
    let start = small(&device.join("ifindex"));
    let address = small(&device.join("address")).and_then(|a| mac(&a));
    let arp = arp(root, interface);
    let effective = |i: usize| -> Option<u8> { Some(global[i]?.max(arp[i]?)) };
    let matches = address.is_some() && address == d.current_mac.as_deref().and_then(mac) && start == small(&device.join("ifindex"));
    Some(Endpoint {
        adapter: adapter(d.device.kind)?,
        interface: interface.clone(),
        path: d.device.path.clone(),
        ifindex: if matches { start.and_then(|n| n.parse().ok()).unwrap_or_default() } else { 0 },
        current_mac: d.current_mac.clone(),
        permanent_mac: d.permanent_mac.clone(),
        addresses: d.v4.addresses.clone(),
        gateway: d.v4.gateway.clone(),
        metric: d.v4.metric,
        arp_ignore: effective(0),
        arp_announce: effective(1),
    })
}

pub(super) fn boot() -> Option<String> {
    if let Some(root) = fixture() {
        return small(&root.join("proc/sys/kernel/random/boot_id")).or_else(|| Some("private-fixture".into()));
    }
    let id = small(Path::new("/proc/sys/kernel/random/boot_id"))?;
    (id.len() == 36 && id.bytes().all(|x| x.is_ascii_hexdigit() || x == b'-')).then_some(id)
}

pub(super) fn read(scan: &Observation) -> Readings {
    let test = fixture();
    let simulated = std::env::var_os("OLO_NM_BUS").is_some_and(|v| !v.is_empty());
    let root = test.as_deref().unwrap_or_else(|| if simulated { Path::new("/dev/null") } else { Path::new("/") });
    let global = arp(root, "all");
    let endpoints = scan.devices.iter().map(|d| endpoint(root, global, d)).collect();
    let order = NetConf::read().order;
    let history = if !scan.devices.iter().any(|d| {
        d.device.kind != Kind::Other && (d.device.state == 120 || d.device.connected() && (expected_v4(&d.v4) || matches!(d.v4.connectivity, Some(1 | 3)) || no_address(d) && ordinary(&d.v4)))
    }) {
        History::default()
    } else if let Some(root) = test {
        fixture_history(&root)
    } else if simulated {
        History::default()
    } else {
        super::super::history::recent()
    };
    let now = super::super::history::now_us();
    Readings { endpoints, order, history, now, losses: Vec::new(), boot: boot().unwrap_or_default() }
}

// Only used with nm-fake and a private root. Never accept a fixture
// from the host's real NetworkManager or the installed repair hook.
fn fixture_history(root: &Path) -> History {
    #[derive(Deserialize)]
    struct Message {
        message: String,
        interface: Option<String>,
        profile: Option<String>,
        at_ms: u64,
        monotonic_us: u64,
    }
    let Some(f) = file(&root.join("run/olo-nm-test/events.jsonl")) else { return History::default() };
    let mut result = History { events: Vec::new(), coverage: Coverage::Recent };
    for (i, line) in std::io::BufReader::new(f.take(512 * 1024 + 1)).lines().enumerate() {
        let Ok(line) = line else { return History::default() };
        if i >= 128 || line.len() > 4096 {
            result.coverage = Coverage::Partial;
            break;
        }
        let Ok(m) = serde_json::from_str::<Message>(&line) else {
            result.coverage = Coverage::Partial;
            continue;
        };
        if let Some(e) = super::super::history::from_message(&m.message, m.interface.as_deref(), m.profile.as_deref(), m.at_ms, m.monotonic_us) {
            result.events.push(e);
        }
    }
    result.events.sort_by_key(|e| e.monotonic_us);
    result
}

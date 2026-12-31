//! Recent NetworkManager incidents. The UI needs the device, address and
//! time, never the connection name, raw journal message or lookup target.

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    net::Ipv4Addr,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    /// Current boot, earliest first. A short history cannot prove that an
    /// earlier conflict, disconnect or address change never happened.
    pub events: Vec<Event>,
    pub coverage: Coverage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Coverage {
    /// No readable NetworkManager history for this boot.
    #[default]
    Unavailable,
    /// A read, time or size limit left a gap in the recent interval.
    Partial,
    /// The available records in the recent interval were read.
    Recent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub interface: String,
    /// NetworkManager connection UUID, when supplied with this entry.
    pub profile: Option<String>,
    /// Wall clock for display, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// Microseconds on this boot's CLOCK_MONOTONIC, for ordering and age.
    pub monotonic_us: u64,
    pub kind: EventKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    Activating,
    Activated,
    Disconnected,
    CurrentMac(String),
    Lease(Ipv4Addr),
    DhcpFailed,
    Conflict { address: Ipv4Addr, peer_mac: Option<String> },
    DefaultRoute { ifindex: u32, gateway: Ipv4Addr, metric: u32, removed: bool },
    DnsFailed,
    CheckSucceeded,
}

const AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_ROWS: usize = 2048;
const MAX_EVENTS: usize = 128;
const MAX_MESSAGE: usize = 4096;
const READ_TIME: Duration = Duration::from_millis(200);
const WAIT_TIME: Duration = Duration::from_millis(250);

/// The same clock as sd_journal_get_monotonic_usec. Zero means unknown.
pub fn now_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts is writable for the duration of this call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 || ts.tv_sec < 0 {
        return 0;
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000).saturating_add(ts.tv_nsec as u64 / 1000)
}

/// Call on demand from a worker. A single slow disk read can exceed
/// the scan budget. Stop waiting then, and never pile up more readers.
pub fn recent() -> History {
    static READING: AtomicBool = AtomicBool::new(false);
    struct Reading;
    impl Drop for Reading {
        fn drop(&mut self) {
            READING.store(false, Ordering::Release);
        }
    }

    if cfg!(test) || std::env::var_os("OLO_NM_BUS").is_some() || std::env::var_os("OLO_NET_ROOT").is_some() {
        return History::default();
    }
    if READING.swap(true, Ordering::Acquire) {
        return History { coverage: Coverage::Partial, ..History::default() };
    }
    let reading = Reading;
    let start = Instant::now();
    let (tx, rx) = mpsc::sync_channel(1);
    let spawn = std::thread::Builder::new().name("network history".into()).spawn(move || {
        let history = Journal::open().map_or_else(History::default, |mut journal| {
            let wall = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            scan(now_us(), wall, || start.elapsed() >= READ_TIME, || journal.previous())
        });
        drop(reading);
        let _ = tx.send(history);
    });
    if spawn.is_err() {
        return History::default();
    }
    rx.recv_timeout(WAIT_TIME.saturating_sub(start.elapsed())).unwrap_or_else(|_| History { coverage: Coverage::Partial, ..History::default() })
}

struct Row {
    monotonic_us: u64,
    at_ms: u64,
    interface: Option<String>,
    profile: Option<String>,
    message: String,
}

fn scan(now: u64, wall: u64, mut expired: impl FnMut() -> bool, mut previous: impl FnMut() -> Result<Option<Row>, ()>) -> History {
    if now == 0 || wall == 0 {
        return History::default();
    }
    let mut history = History::default();
    let mut complete = false;
    let mut gap = false;
    let mut recent = false;
    for _ in 0..MAX_ROWS {
        if expired() || history.events.len() == MAX_EVENTS {
            break;
        }
        let row = match previous() {
            Ok(None) => {
                complete = true;
                break;
            }
            Ok(Some(row)) => row,
            Err(()) => break,
        };
        if now.saturating_sub(row.monotonic_us) > AGE.as_micros() as u64 {
            complete = true;
            gap |= !recent;
            break;
        }
        // Suspend stops CLOCK_MONOTONIC. Also reject old wall timestamps,
        // but never use their order to prove which event came first.
        if row.monotonic_us == 0 || row.monotonic_us > now || row.at_ms == 0 || row.at_ms > wall || wall - row.at_ms > AGE.as_millis() as u64 {
            gap = true;
            continue;
        }
        recent = true;
        if let Some(event) = from_message(&row.message, row.interface.as_deref(), row.profile.as_deref(), row.at_ms, row.monotonic_us) {
            history.events.push(event);
        }
    }
    history.events.reverse();
    history.coverage = if gap || !complete {
        Coverage::Partial
    } else if recent {
        Coverage::Recent
    } else {
        Coverage::Unavailable
    };
    history
}

fn uuid(s: &str) -> Option<String> {
    (s.len() == 36 && s.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })).then(|| s.to_ascii_lowercase())
}

fn mac(s: &str) -> Option<String> {
    let mut octets = [0; 6];
    let mut parts = s.split(':');
    for octet in &mut octets {
        let part = parts.next()?;
        if part.len() != 2 || !part.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        *octet = u8::from_str_radix(part, 16).ok()?;
    }
    (parts.next().is_none() && octets[0] & 1 == 0 && octets != [0; 6]).then(|| s.to_ascii_lowercase())
}

fn address(s: &str) -> Option<Ipv4Addr> {
    let ip = s.parse::<Ipv4Addr>().ok()?;
    (!ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() && !ip.is_loopback()).then_some(ip)
}

// The logged number is wall time. Only the journal supplies our timestamps.
fn body(message: &str) -> Option<&str> {
    if message.len() > MAX_MESSAGE || message.chars().any(char::is_control) {
        return None;
    }
    let line = message.trim();
    if !line.starts_with('<') {
        return Some(line);
    }
    let (level, rest) = line.split_once('>')?;
    if !matches!(level, "<trace" | "<debug" | "<info" | "<warn" | "<error") {
        return None;
    }
    let (stamp, message) = rest.trim_start().strip_prefix('[')?.split_once("] ")?;
    let (secs, fraction) = stamp.split_once('.')?;
    secs.parse::<u64>().ok()?;
    (fraction.len() == 4 && fraction.bytes().all(|b| b.is_ascii_digit())).then_some(message)
}

// Debug builds may print a bracketed object ID immediately after the
// component. It has no bearing on the device's identity.
fn component<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(name)?;
    let Some(tag) = rest.strip_prefix('[') else { return Some(rest) };
    let (tag, rest) = tag.split_once(']')?;
    let hex = tag.strip_prefix("0x").unwrap_or(tag);
    (!hex.is_empty() && hex.len() <= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(rest)
}

fn device(text: &str, profile: &mut Option<String>) -> Option<EventKind> {
    use EventKind::*;
    if let Some(start) = text.strip_prefix("Activation: starting connection '") {
        let (_, id) = start.strip_suffix(')')?.rsplit_once("' (")?;
        let id = uuid(id)?;
        if profile.as_ref().is_some_and(|known| known != &id) {
            return None;
        }
        *profile = Some(id);
        return Some(Activating);
    }
    if text == "Activation: successful, device activated." {
        return Some(Activated);
    }
    if let Some(change) = text.strip_prefix("state change: ") {
        let (_, rest) = change.split_once(" -> ")?;
        let (to, _) = rest.split_once(" (reason '")?;
        return matches!(to, "disconnected" | "unavailable" | "unmanaged" | "failed").then_some(Disconnected);
    }
    if let Some(rest) = text.strip_prefix("set-hw-addr: ") {
        let (op, rest) = rest.split_once(" MAC address to ")?;
        let (value, _) = rest.strip_suffix(')')?.split_once(" (")?;
        if matches!(op, "set" | "reset" | "set-cloned") {
            return Some(CurrentMac(mac(value)?));
        }
        return None;
    }
    if text.starts_with("ip:dhcp4: DHCP failing: ") {
        return Some(DhcpFailed);
    }
    let (ip, peer) = if let Some(rest) = text.strip_prefix("conflict detected for IP address ") {
        rest.split_once(" with host ")?
    } else {
        text.strip_prefix("IP address ")?.split_once(" cannot be configured because it is already in use in the network by host ")?
    };
    let peer_mac = if peer == "00:00:00:00:00:00" { None } else { Some(mac(peer)?) };
    Some(Conflict { address: address(ip)?, peer_mac })
}

fn dhcp(text: &str) -> Option<EventKind> {
    if matches!(text, "notify: event=fail" | "notify: event=timeout" | "DHCP event (reason: 'timeout')") {
        return Some(EventKind::DhcpFailed);
    }
    // "no lease" also follows an ordinary cancellation. An offer still
    // undergoing address collision detection is not an accepted lease.
    let lease = text.strip_prefix("state changed new lease, address=")?;
    if let Some(ip) = lease.strip_suffix(", acd conflict") {
        return Some(EventKind::Conflict { address: address(ip)?, peer_mac: None });
    }
    Some(EventKind::Lease(address(lease)?))
}

/// Normalize a message from an already identified NetworkManager source.
/// When the journal also supplies NM_DEVICE, both names must agree.
pub fn from_message(message: &str, interface: Option<&str>, profile: Option<&str>, at_ms: u64, monotonic_us: u64) -> Option<Event> {
    let line = body(message)?;
    let mut profile = match profile {
        Some(id) => Some(uuid(id)?),
        None => None,
    };
    let (name, kind) = if let Some(rest) = component(line, "device") {
        let (name, text) = rest.strip_prefix(" (")?.split_once("): ")?;
        (name, device(text, &mut profile)?)
    } else if let Some(rest) = line.strip_prefix("dhcp4 (") {
        let (name, text) = rest.split_once("): ")?;
        (name, dhcp(text)?)
    } else if let Some(rest) = line.strip_prefix("connectivity: (") {
        let (who, what) = rest.split_once(") ")?;
        let (name, request) = who.split_once(",IPv4,")?;
        request.parse::<u64>().ok()?;
        let kind = if what == "check completed: LIMITED; resolve-error" {
            EventKind::DnsFailed
        } else if what.starts_with("check completed: FULL; ") {
            EventKind::CheckSucceeded
        } else {
            return None;
        };
        (name, kind)
    } else {
        // A primary connection change alone says nothing about a loss.
        // Keep additions too so we can recognize a change in priority.
        let (name, route) = component(line, "platform")?.strip_prefix(": (")?.split_once(") ")?;
        let (change, route) = route.strip_prefix("signal: route   4 ")?.split_once(": type unicast ")?;
        let removed = match change {
            "removed" => true,
            "  added" => false,
            _ => return None,
        };
        let route = route.strip_prefix("table 254 ").unwrap_or(route);
        let (via, dev) = route.strip_prefix("0.0.0.0/0 via ")?.split_once(" dev ")?;
        let gateway = address(via)?;
        let (index, rest) = dev.split_once(" metric ")?;
        let ifindex = index.parse::<u32>().ok().filter(|i| *i != 0)?;
        let metric = rest.split_ascii_whitespace().next()?.parse().ok()?;
        (name, EventKind::DefaultRoute { ifindex, gateway, metric, removed })
    };
    if name.is_empty()
        || name.len() >= libc::IFNAMSIZ
        || matches!(name, "." | "..")
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        || interface.is_some_and(|other| other != name)
        || at_ms == 0
        || monotonic_us == 0
    {
        return None;
    }
    Some(Event { interface: name.to_owned(), profile, at_ms, monotonic_us, kind })
}

// libsystemd is optional. The context and all borrowed fields belong to
// one thread, and no journal descriptor survives the read.
type Handle = *mut c_void;
type Step = unsafe extern "C" fn(Handle) -> c_int;
type GetData = unsafe extern "C" fn(Handle, *const c_char, *mut *const c_void, *mut usize) -> c_int;

#[repr(C, align(8))]
struct Boot([u8; 16]);

struct Journal {
    _lib: libloading::Library,
    handle: Handle,
    close: unsafe extern "C" fn(Handle),
    back: Step,
    realtime: unsafe extern "C" fn(Handle, *mut u64) -> c_int,
    monotonic: unsafe extern "C" fn(Handle, *mut u64, *mut Boot) -> c_int,
    get: GetData,
}

impl Drop for Journal {
    fn drop(&mut self) {
        // SAFETY: the context is closed once, before the library drops.
        unsafe { (self.close)(self.handle) };
    }
}

impl Journal {
    fn open() -> Option<Self> {
        use std::fmt::Write;
        const LOCAL_SYSTEM: c_int = (1 << 0) | (1 << 2);
        type Open = unsafe extern "C" fn(*mut Handle, c_int) -> c_int;
        type GetBoot = unsafe extern "C" fn(*mut Boot) -> c_int;
        type AddMatch = unsafe extern "C" fn(Handle, *const c_void, usize) -> c_int;
        type Threshold = unsafe extern "C" fn(Handle, usize) -> c_int;

        // SAFETY: the signatures and flags are those of sd-journal.h
        // and sd-id128.h. The boot ID union holds 16 bytes aligned as
        // two uint64_t values. Resolve everything before opening.
        unsafe {
            let lib = libloading::Library::new("libsystemd.so.0").ok()?;
            let open = *lib.get::<Open>(b"sd_journal_open").ok()?;
            let get_boot = *lib.get::<GetBoot>(b"sd_id128_get_boot").ok()?;
            let threshold = *lib.get::<Threshold>(b"sd_journal_set_data_threshold").ok()?;
            let add_match = *lib.get::<AddMatch>(b"sd_journal_add_match").ok()?;
            let tail = *lib.get::<Step>(b"sd_journal_seek_tail").ok()?;
            let close = *lib.get(b"sd_journal_close").ok()?;
            let back = *lib.get(b"sd_journal_previous").ok()?;
            let realtime = *lib.get(b"sd_journal_get_realtime_usec").ok()?;
            let monotonic = *lib.get(b"sd_journal_get_monotonic_usec").ok()?;
            let get = *lib.get(b"sd_journal_get_data").ok()?;

            let mut id = Boot([0; 16]);
            if get_boot(&mut id) < 0 {
                return None;
            }
            let mut boot = String::from("_BOOT_ID=");
            for byte in id.0 {
                write!(boot, "{byte:02x}").ok()?;
            }
            let mut handle = ptr::null_mut();
            if open(&mut handle, LOCAL_SYSTEM) < 0 || handle.is_null() {
                return None;
            }
            let journal = Self { _lib: lib, handle, close, back, realtime, monotonic, get };
            // The threshold is only a hint. Leave space for the field
            // name and reject truncated values explicitly below.
            if threshold(handle, MAX_MESSAGE + 64) < 0 {
                return None;
            }
            // Match fields supplied by journald. An arbitrary process
            // can put NetworkManager in its own SYSLOG_IDENTIFIER.
            for field in [boot.as_str(), "_SYSTEMD_UNIT=NetworkManager.service", "_COMM=NetworkManager", "_UID=0"] {
                if add_match(handle, field.as_ptr().cast(), field.len()) < 0 {
                    return None;
                }
            }
            (tail(handle) >= 0).then_some(journal)
        }
    }

    fn field(&mut self, name: &CStr, max: usize) -> Result<Option<String>, ()> {
        let mut data = ptr::null();
        let mut len = 0;
        // SAFETY: the name is NUL-terminated and both outputs are writable.
        let result = unsafe { (self.get)(self.handle, name.as_ptr(), &mut data, &mut len) };
        if result == -libc::ENOENT {
            return Ok(None);
        }
        if result < 0 || data.is_null() || len > name.to_bytes().len() + 1 + max {
            return Err(());
        }
        // SAFETY: get_data succeeded. Copy this bounded field before
        // any further call that could invalidate its borrowed storage.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) };
        let value = bytes.strip_prefix(name.to_bytes()).and_then(|s| s.strip_prefix(b"=")).ok_or(())?;
        Ok(Some(std::str::from_utf8(value).map_err(|_| ())?.to_owned()))
    }

    fn previous(&mut self) -> Result<Option<Row>, ()> {
        let (mut realtime, mut monotonic_us) = (0, 0);
        // SAFETY: the context is live and timestamps are writable. A
        // null boot ID rejects timestamps from any other boot.
        unsafe {
            match (self.back)(self.handle) {
                0 => return Ok(None),
                n if n < 0 => return Err(()),
                _ => {}
            }
            if (self.monotonic)(self.handle, &mut monotonic_us, ptr::null_mut()) < 0 || (self.realtime)(self.handle, &mut realtime) < 0 {
                return Err(());
            }
        }
        Ok(Some(Row {
            monotonic_us,
            at_ms: realtime / 1000,
            message: self.field(c"MESSAGE", MAX_MESSAGE)?.ok_or(())?,
            interface: self.field(c"NM_DEVICE", 64)?,
            profile: self.field(c"NM_CONNECTION", 64)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &str = "00000000-0000-4000-8000-000000000001";
    const CONFLICT: &str = "device (dock0): conflict detected for IP address 192.0.2.25 with host 02:00:00:00:00:A2";
    const LEASE: &str = "dhcp4 (dock0): state changed new lease, address=192.0.2.25";
    const ACTIVATED: &str = "device (dock0): Activation: successful, device activated.";
    const NOW: u64 = 100_000_000_000;
    const WALL: u64 = 1_800_000_000_000;

    fn row(ago_us: u64, text: &str) -> Row {
        Row { monotonic_us: NOW - ago_us, at_ms: WALL - ago_us / 1000, message: text.to_owned(), interface: None, profile: None }
    }

    fn read(rows: impl IntoIterator<Item = Row>) -> History {
        let mut rows = rows.into_iter();
        scan(NOW, WALL, || false, || Ok(rows.next()))
    }

    fn kind(line: &str) -> Option<EventKind> {
        from_message(line, None, None, WALL, NOW).map(|e| e.kind)
    }

    #[test]
    fn a_conflict_keeps_the_address_mac_and_exact_time_after_activation() {
        let mut conflict = row(300_000_000, &format!("<info>  [1800000000.0000] {CONFLICT}"));
        conflict.profile = Some(PROFILE.to_owned());
        conflict.interface = Some("dock0".into());
        let history = read([
            conflict,
            row(300_013_451, ACTIVATED),
            row(300_031_000, LEASE),
            row(300_034_001, &format!("{LEASE}, acd pending")),
            row(300_055_000, &format!("device (dock0): Activation: starting connection 'Workshop' ({PROFILE})")),
            row(300_210_000, "device (wifi0): set-hw-addr: set-cloned MAC address to 02:00:00:00:00:A2 (stable-ssid)"),
        ]);
        assert_eq!(history.coverage, Coverage::Recent);
        let [mac, start, lease, up, duplicate] = &history.events[..] else { panic!("{history:?}") };
        assert_eq!(mac.interface, "wifi0");
        assert_eq!(mac.kind, EventKind::CurrentMac("02:00:00:00:00:a2".into()));
        assert_eq!(start.kind, EventKind::Activating);
        assert_eq!(start.profile.as_deref(), Some(PROFILE));
        let address = Ipv4Addr::new(192, 0, 2, 25);
        assert_eq!(lease.kind, EventKind::Lease(address));
        assert_eq!(lease.profile, None);
        assert_eq!(up.kind, EventKind::Activated);
        assert_eq!(duplicate.monotonic_us - up.monotonic_us, 13_451);
        assert_eq!(duplicate.at_ms, WALL - 300_000);
        assert_eq!(duplicate.interface, "dock0");
        assert_eq!(duplicate.profile.as_deref(), Some(PROFILE));
        assert_eq!(duplicate.kind, EventKind::Conflict { address, peer_mac: Some("02:00:00:00:00:a2".into()) });
    }

    #[test]
    fn an_unidentified_conflict_cannot_name_an_adapter() {
        let address = Ipv4Addr::new(192, 0, 2, 25);
        let duplicate = "device (dock0): IP address 192.0.2.25 cannot be configured because it is already in use in the network by host 02:AB:10:20:30:40";
        assert_eq!(kind(duplicate), Some(EventKind::Conflict { address, peer_mac: Some("02:ab:10:20:30:40".into()) }));
        assert_eq!(kind(&format!("{LEASE}, acd conflict")), Some(EventKind::Conflict { address, peer_mac: None }));
        assert_eq!(kind(&CONFLICT.replace("02:00:00:00:00:A2", "00:00:00:00:00:00")), Some(EventKind::Conflict { address, peer_mac: None }));
        assert!(from_message(CONFLICT, Some("dock1"), Some(PROFILE), WALL, NOW).is_none());
        let start = format!("device (dock0): Activation: starting connection 'Workshop' ({PROFILE})");
        assert!(from_message(&start, Some("dock0"), Some("00000000-0000-4000-8000-000000000002"), WALL, NOW).is_none());
        for invalid in [
            format!("audit: message={CONFLICT}"),
            format!("{CONFLICT} with host 02:ab:10:20:30:40"),
            format!("{CONFLICT}\n{LEASE}"),
            CONFLICT.replace("dock0", "../dock0"),
            CONFLICT.replace("(dock0)", "(dock0)[Open vSwitch port]"),
            CONFLICT.replace("192.0.2.25", "192.0.2.500"),
            CONFLICT.replace("02:00", "ff:ff"),
            CONFLICT.replace(":A2", ":A"),
        ] {
            assert_eq!(kind(&invalid), None, "{invalid}");
        }
    }

    #[test]
    fn a_canceled_lease_and_a_failed_mac_change_are_not_evidence() {
        for message in [
            "dhcp4 (dock0): canceled DHCP transaction",
            "dhcp4 (dock0): state changed no lease",
            "dhcp4 (dock0): activation: beginning transaction (timeout in 45 seconds)",
            "dhcp6 (dock0): notify: event=timeout",
            "device (wifi0): set-hw-addr: failed to set MAC address to 02:00:00:00:00:A2 (scanning)",
        ] {
            assert_eq!(kind(message), None, "{message}");
        }
        assert_eq!(kind("dhcp4 (dock0): notify: event=timeout"), Some(EventKind::DhcpFailed));
        assert_eq!(kind("device[0xabc123] (dock0): ip:dhcp4: DHCP failing: timeout getting lease"), Some(EventKind::DhcpFailed));
        assert_eq!(kind("device (dock0): state change: deactivating -> disconnected (reason 'user-requested', managed-type: 'full')"), Some(EventKind::Disconnected));
    }

    #[test]
    fn only_main_table_default_routes_and_failed_dns_lookups_count() {
        let lost = "platform: (dock0) signal: route   4 removed: type unicast 0.0.0.0/0 via 192.0.2.1 dev 4 metric 100 mss 0 rt-src dhcp";
        let gateway = Ipv4Addr::new(192, 0, 2, 1);
        assert_eq!(kind(lost), Some(EventKind::DefaultRoute { ifindex: 4, gateway, metric: 100, removed: true }));
        assert_eq!(kind(&lost.replace("removed", "  added")), Some(EventKind::DefaultRoute { ifindex: 4, gateway, metric: 100, removed: false }));
        assert_eq!(kind(&lost.replace("dev 4", "dev 0")), None);
        assert_eq!(kind(&lost.replace("route   4", "route   6")), None);
        assert_eq!(kind(&lost.replace("0.0.0.0/0", "192.0.2.0/24")), None);
        assert_eq!(kind(&lost.replace("unicast", "unicast table 100")), None);
        assert_eq!(kind("policy: set 'Workshop' (wifi0) as default for IPv4 routing and DNS"), None);
        let dns = "connectivity: (dock0,IPv4,42) check completed: LIMITED; resolve-error";
        assert_eq!(kind(dns), Some(EventKind::DnsFailed));
        assert_eq!(kind(&dns.replace("IPv4", "IPv6")), None);
        assert_eq!(kind(&dns.replace("resolve-error", "timeout")), None);
        assert_eq!(kind("dns-mgr: update-dns: plugin setup failed"), None);
    }

    #[test]
    fn an_unreadable_or_stale_history_is_distinct_from_a_clean_reading() {
        assert_eq!(read([]).coverage, Coverage::Unavailable);
        assert_eq!(read([row(0, "manager: NetworkManager state is now CONNECTED_GLOBAL")]).coverage, Coverage::Recent);
        let stale = read([row(90_000_000_000, CONFLICT)]);
        assert_eq!(stale.coverage, Coverage::Partial);
        assert!(stale.events.is_empty());
        let mut suspended = row(10_000, CONFLICT);
        suspended.at_ms -= 90_000_000;
        let mut future = row(0, CONFLICT);
        future.monotonic_us += 1;
        let history = read([future, suspended, row(20_000, LEASE)]);
        assert_eq!(history.coverage, Coverage::Partial);
        assert_eq!(history.events, [from_message(LEASE, None, None, WALL - 20, NOW - 20_000).unwrap()]);
        let mut rows = [Ok(Some(row(0, CONFLICT))), Err(())].into_iter();
        let history = scan(NOW, WALL, || false, || rows.next().unwrap());
        assert_eq!(history.coverage, Coverage::Partial);
        assert_eq!(history.events.len(), 1);
    }

    #[test]
    fn only_a_bounded_tail_is_read_even_when_no_incident_matches() {
        for (line, cap) in [(CONFLICT, MAX_EVENTS), ("manager: state changed", MAX_ROWS)] {
            let mut reads = 0;
            let history = scan(
                NOW,
                WALL,
                || false,
                || {
                    reads += 1;
                    assert!(reads <= cap);
                    Ok(Some(row(reads as u64, line)))
                },
            );
            assert_eq!(history.coverage, Coverage::Partial);
            assert_eq!(reads, cap);
            assert!(history.events.len() <= MAX_EVENTS);
        }
        let history = scan(NOW, WALL, || true, || panic!("read after the deadline"));
        assert_eq!(history.coverage, Coverage::Partial);
        assert_eq!(kind(&format!("{CONFLICT}{}", " ".repeat(MAX_MESSAGE))), None);
    }
}

//! olo-wifi-heal: a root service that watches Wi-Fi and resets a chip
//! whose firmware has stopped joining, then joins the network again.
//!
//! On the Apple machines' Broadcom chips (brcmfmac, BCM4388 here) the
//! firmware can get into a state where every join fails without ever
//! associating (wpa_supplicant's "ASSOC-REJECT status_code=16", which
//! brcmfmac reports for any failed join, not something the access point
//! said) or a scan never finishes ("Reject scan trigger since one is
//! already pending"), and stays so until the driver starts it again: 38
//! hours on 2026-10-31, while NetworkManager told the person their
//! password was wrong. Resetting the device (the driver unbound and bound
//! again, which reloads the firmware) joins at once.
//!
//! Event-driven, nothing polled: NetworkManager's device states and
//! wpa_supplicant's interface states come as D-Bus signals; the only
//! timer is a stuck scan's, armed while a scan runs. A join that failed
//! without the supplicant ever getting past associating, after at least
//! two tries, may be the firmware's; but on this chip, which does the
//! handshake itself, a wrong password fails just the same (status 16,
//! never associated: measured 2026-11-01). So the reset is the test:
//! after it the same network is joined again, and if that fails the same
//! way the chip wasn't at fault (the password, most likely), which is
//! recorded, and that network isn't reset for again until it has joined.
//! Resets are rate limited (one in three minutes, four an hour) and only
//! for drivers known to recover this way. What it did goes to the journal and to
//! `/run/olo/wifi-heal.json`, which Olo's session tells the person of.
//!
//! Installed as a root-owned copy (`/usr/local/libexec/olo-wifi-heal`,
//! `olo-wifi-heal.service`) by Olo Doctor, never run from the person's
//! home: a program they can write to must not run as root.
//! `olo-wifi-heal --status` prints the report; `OLO_WIFI_HEAL_DEBUG=1`
//! logs every event it hears. Its source's fingerprint is in the file
//! (`SOURCE`), for Olo Doctor.

use std::{
    collections::HashMap,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod bluetooth;
mod driver;
mod memory;

use driver::{Adapter, Target};

use serde::{Deserialize, Serialize};
use zbus::blocking::Connection;
use zvariant::{OwnedObjectPath, OwnedValue};

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const NM_ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const WPA: &str = "fi.w1.wpa_supplicant1";
const WPA_IFACE: &str = "fi.w1.wpa_supplicant1.Interface";
const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_MANAGER: &str = "org.freedesktop.login1.Manager";
const PROPS: &str = "org.freedesktop.DBus.Properties";

/// Drivers whose firmware a reset brings back.
const DRIVERS: &[&str] = &["brcmfmac"];
/// A scan running this long has stuck.
const STUCK_SCAN: Duration = Duration::from_secs(120);
const MIN_GAP: Duration = Duration::from_secs(180);
const PER_HOUR: usize = 4;
const REPORT: &str = "/run/olo/wifi-heal.json";

// NM_DEVICE_STATE_*.
const PREPARE: u32 = 40;
const NEED_AUTH: u32 = 60;
const DISCONNECTED: u32 = 30;
const ACTIVATED: u32 = 100;
const FAILED: u32 = 120;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Heal {
    /// Seconds since the epoch.
    pub at: u64,
    pub interface: String,
    pub driver: String,
    /// Why it was reset.
    pub why: String,
    /// The network it joined again after the reset, once it has.
    pub rejoined: Option<String>,
    /// The reset failed, or was held back (rate limit, driver): why.
    pub error: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub heals: Vec<Heal>,
    /// Proactive high-order memory compactions performed since the report began.
    pub compactions: u64,
    /// Seconds since the epoch of the latest proactive compaction.
    pub last_compaction: Option<u64>,
}

enum Ev {
    /// NetworkManager's device `path` went from `old` to `new`.
    Nm { path: String, new: u32, old: u32, reason: u32 },
    /// A supplicant interface's properties changed.
    Wpa { source: Supplicant, state: Option<String>, scanning: Option<bool> },
    /// A scan's deadline (by the scan's number, to ignore a finished one).
    ScanDeadline { interface: String, scan: u64 },
    /// A Bluetooth controller stopped answering (`bluetooth`), and why.
    Bluetooth { hci: String, target: Target, why: String },
    /// A PCI Bluetooth controller has no bound driver (e.g. probe failed `-ENOMEM`).
    BluetoothUnbound { address: String, driver: String, target: Target, why: String },
    /// A while after controller `hci` was reset (its heal timestamp): back?
    BluetoothBack { hci: String, target: Target, at: u64 },
    /// Check contiguous high-order memory and proactively compact if fragmented.
    MemoryCheck { why: &'static str },
    /// `systemd-logind` sleep/wake transition (`sleeping == true` before suspend).
    PrepareForSleep { sleeping: bool },
}

/// A supplicant restart can reuse an interface path for another radio.
#[derive(PartialEq)]
struct Supplicant {
    owner: String,
    path: String,
}

impl Supplicant {
    fn name(&self, conn: &Connection) -> Option<String> {
        let name = prop(conn, &self.owner, &self.path, WPA_IFACE, "Ifname")?;
        // The old process can still answer under its unique bus name
        // after another process has taken over the public one.
        let reply = conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetNameOwner", &(WPA,)).ok()?;
        (reply.body().deserialize::<String>().ok()? == self.owner).then_some(name)
    }
}

/// What is followed of each Wi-Fi interface.
#[derive(Default)]
struct Iface {
    target: Option<Target>,
    /// The join under way: tries to associate, and whether one got
    /// further.
    joining: bool,
    associating: u32,
    associated: bool,
    /// The connection being joined (its settings' path) and network.
    connection: Option<OwnedObjectPath>,
    ssid: Option<String>,
    scan: u64,
    scanning: Option<Supplicant>,
    /// Reset: rejoin this once the device is back.
    rejoin: Option<(OwnedObjectPath, String, usize)>,
}

impl Iface {
    fn stuck_scan(&mut self, conn: &Connection, name: &str, scan: u64) -> bool {
        if self.scan != scan {
            return false;
        }
        // A completion signal may be missing or queued behind this
        // deadline. Confirm with the original process before a reset.
        let Some(source) = self.scanning.take() else { return false };
        prop::<bool>(conn, &source.owner, &source.path, WPA_IFACE, "Scanning") == Some(true) && source.name(conn).as_deref() == Some(name)
    }

    fn observe(&mut self, target: Option<Target>) {
        if self.target == target {
            return;
        }
        // A bind gives the same chip a new driver link. Only the intended
        // rejoin survives that transition. Old scans and join failures expire.
        let same = self.target.as_ref().zip(target.as_ref()).is_some_and(|(old, new)| old.same_hardware(new));
        let rejoin = if same { self.rejoin.take() } else { None };
        *self = Self { target, scan: self.scan.wrapping_add(1), rejoin, ..Self::default() };
    }
}

struct Healer {
    conn: Connection,
    tx: mpsc::Sender<Ev>,
    ifaces: HashMap<String, Iface>,
    resets: Vec<Instant>,
    /// Bluetooth controllers' resets, limited as Wi-Fi's are, apart.
    bt_resets: Vec<Instant>,
    /// Proactive high-order memory compaction guard.
    compactor: memory::Compactor,
    report: Report,
    /// Connections a reset didn't help (their joins fail on their own:
    /// the password), until they join.
    not_the_chip: Vec<OwnedObjectPath>,
    /// The connection joined again after a reset, and its heal's entry:
    /// if this join fails the same way, the reset didn't help.
    retrying: Option<(OwnedObjectPath, usize, String)>,
}

fn log(msg: impl AsRef<str>) {
    eprintln!("olo-wifi-heal: {}", msg.as_ref());
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn prop<T: TryFrom<OwnedValue>>(conn: &Connection, dest: &str, path: &str, iface: &str, name: &str) -> Option<T> {
    let reply = conn.call_method(Some(dest), path, Some(PROPS), "Get", &(iface, name)).ok()?;
    let v: OwnedValue = reply.body().deserialize().ok()?;
    T::try_from(v).ok()
}

fn wifi(sys: &Path, name: &str) -> Option<Target> {
    Target::observe(sys, Adapter::Wifi(name.into())).ok()
}

/// Unbind the device observed at the start of this scan or join. The
/// exclusive reset lock stays held through the wait and memory retries.
fn reset_device(name: &str, target: &Target) -> Result<(), String> {
    let id = target.id();
    let reset = target.begin(Path::new("/sys")).map_err(|e| format!("unbinding {id}: {e}"))?;
    std::thread::sleep(Duration::from_secs(2));
    match memory::bind_with_reclaim(&reset) {
        Ok(level) => {
            if level != memory::ReclaimLevel::None {
                log(format!("{name}: bound {id} {}", level.describe()));
            }
            Ok(())
        }
        Err(e) => Err(format!("binding {id}: {e}")),
    }
}

fn write_report(report: &Report) {
    let path = Path::new(REPORT);
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/run")));
    let tmp = path.with_extension("new");
    if std::fs::write(&tmp, serde_json::to_string_pretty(report).unwrap_or_default()).is_ok() {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::rename(&tmp, path);
    }
}

impl Healer {
    fn push_heal(&mut self, heal: Heal) {
        self.report.heals.push(heal);
        let excess = self.report.heals.len().saturating_sub(20);
        if excess > 0 {
            self.report.heals.drain(..excess);
            for i in self.ifaces.values_mut() {
                if let Some((_, _, at)) = &mut i.rejoin {
                    *at = at.saturating_sub(excess);
                }
            }
            if let Some((_, at, _)) = &mut self.retrying {
                *at = at.saturating_sub(excess);
            }
        }
        write_report(&self.report);
    }

    /// Check high-order memory fragmentation and proactively compact if needed.
    fn check_memory(&mut self, why: &str) {
        if let Some(run) = self.compactor.check_and_compact() {
            log(format!("memory ({why}): recovered contiguous memory {} (4 MiB blocks: {} -> {})", run.level.describe(), run.before, run.after));
            self.report.compactions += 1;
            self.report.last_compaction = Some(now());
            write_report(&self.report);
        }
    }

    /// Controller `hci` stopped answering: reset it (within the limits),
    /// say so, and look a while after whether it's back.
    fn heal_bluetooth(&mut self, hci: String, target: Target, why: String) {
        let at = now();
        let mut heal = Heal { at, interface: hci.clone(), driver: target.driver().to_owned(), why: why.clone(), rejoined: None, error: None };
        self.bt_resets.retain(|t| t.elapsed() < Duration::from_secs(3600));
        if self.bt_resets.last().is_some_and(|t| t.elapsed() < MIN_GAP) {
            heal.error = Some("not reset: one was moments ago".into());
        } else if self.bt_resets.len() >= PER_HOUR {
            heal.error = Some(format!("not reset: {PER_HOUR} resets in the last hour already"));
        } else {
            log(format!("Bluetooth: {hci} ({}) doesn't answer ({why}): resetting it", heal.driver));
            self.bt_resets.push(Instant::now());
            match bluetooth::reset(&target) {
                Ok(level) => {
                    if level != memory::ReclaimLevel::None {
                        log(format!("Bluetooth: {hci} ({}) bound again {}", heal.driver, level.describe()));
                    }
                }
                Err(e) => heal.error = Some(format!("the reset failed: {e}")),
            }
        }
        if let Some(e) = &heal.error {
            log(format!("Bluetooth: {hci}: {e}"));
        }
        let held = heal.error.is_some();
        self.push_heal(heal);
        if !held {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(15));
                let _ = tx.send(Ev::BluetoothBack { hci, target, at });
            });
        }
    }

    /// PCI Bluetooth controller `address` has no bound driver (e.g. probe failed
    /// with `-ENOMEM`): bind it again, reclaiming contiguous memory if needed.
    fn heal_unbound_bluetooth(&mut self, address: String, driver: String, target: Target, why: String) {
        // Ignore stale kmsg `-12` events if the device is already bound again
        // (e.g. from an earlier attempt inside `bind_with_reclaim`).
        if Path::new("/sys/bus/pci/devices").join(&address).join("driver").exists() {
            return;
        }
        let at = now();
        self.bt_resets.retain(|t| t.elapsed() < Duration::from_secs(3600));
        let mut heal = Heal { at, interface: "hci0".into(), driver: driver.clone(), why: why.clone(), rejoined: None, error: None };
        if self.bt_resets.last().is_some_and(|t| t.elapsed() < MIN_GAP) {
            heal.error = Some("not reset: one was moments ago".into());
        } else if self.bt_resets.len() >= PER_HOUR {
            heal.error = Some(format!("not reset: {PER_HOUR} resets in the last hour already"));
        } else {
            log(format!("Bluetooth: {address} ({driver}) is unbound ({why}): binding it"));
            self.bt_resets.push(Instant::now());
            match bluetooth::rebind_pci(&target) {
                Ok(None) => {
                    self.bt_resets.pop();
                    return;
                }
                Ok(Some((hci, level))) => {
                    let iface = hci.unwrap_or_else(|| "hci0".into());
                    heal.interface = iface.clone();
                    if level != memory::ReclaimLevel::None {
                        log(format!("Bluetooth: {address} ({driver}) bound as {iface} {}", level.describe()));
                    } else {
                        log(format!("Bluetooth: {address} ({driver}) bound as {iface}"));
                    }
                }
                Err(e) => heal.error = Some(format!("the reset failed: {e}")),
            }
        }
        if let Some(e) = &heal.error {
            log(format!("Bluetooth: {address}: {e}"));
        }
        let held = heal.error.is_some();
        let hci = heal.interface.clone();
        self.push_heal(heal);
        if !held {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(15));
                let _ = tx.send(Ev::BluetoothBack { hci, target, at });
            });
        }
    }

    /// A reset device can come back as wlan0 and be renamed.
    fn name_of(&self, path: &str) -> Option<String> {
        let kind: u32 = prop(&self.conn, NM, path, NM_DEVICE, "DeviceType")?;
        if kind == 2 { prop(&self.conn, NM, path, NM_DEVICE, "Interface") } else { None }
    }

    fn iface(&mut self, name: &str) -> &mut Iface {
        let i = self.ifaces.entry(name.to_owned()).or_default();
        i.observe(wifi(Path::new("/sys"), name));
        i
    }

    fn handle(&mut self, ev: Ev) {
        if std::env::var_os("OLO_WIFI_HEAL_DEBUG").is_some() {
            match &ev {
                Ev::Nm { path, new, old, reason } => log(format!("(nm {path}: {old} -> {new}, reason {reason})")),
                Ev::Wpa { source, state, scanning } => log(format!("(wpa {}: state {state:?} scanning {scanning:?})", source.path)),
                Ev::ScanDeadline { interface, scan } => log(format!("(scan deadline {interface} #{scan})")),
                Ev::Bluetooth { hci, why, .. } => log(format!("(bluetooth {hci}: {why})")),
                Ev::BluetoothUnbound { address, driver, why, .. } => log(format!("(bluetooth unbound {address} {driver}: {why})")),
                Ev::BluetoothBack { hci, at, .. } => log(format!("(bluetooth {hci} back? @{at})")),
                Ev::MemoryCheck { why } => log(format!("(memory check: {why})")),
                Ev::PrepareForSleep { sleeping } => log(format!("(prepare for sleep: {sleeping})")),
            }
        }
        match ev {
            Ev::Nm { path, new, old, reason } => {
                let Some(name) = self.name_of(&path) else { return };
                // A join starts (not its own retry after asking for secrets).
                if new == PREPARE && old != NEED_AUTH {
                    let (connection, ssid) = self.joining(&path);
                    let i = self.iface(&name);
                    *i = Iface { target: i.target.take(), scan: i.scan, scanning: i.scanning.take(), rejoin: i.rejoin.take(), joining: true, connection, ssid, ..Iface::default() };
                } else if new == ACTIVATED {
                    let i = self.iface(&name);
                    i.joining = false;
                    i.rejoin = None;
                    let joined = i.connection.clone();
                    if let Some(c) = &joined {
                        self.not_the_chip.retain(|x| x != c);
                    }
                    // Joined again after a reset: healed.
                    if let Some((c, at, ssid)) = self.retrying.take()
                        && Some(&c) == joined.as_ref()
                        && let Some(h) = self.report.heals.get_mut(at)
                    {
                        log(format!("{name}: joined {ssid} after the reset"));
                        h.rejoined = Some(ssid);
                        write_report(&self.report);
                    }
                } else if new == FAILED && old != FAILED {
                    let i = self.iface(&name);
                    let (tries, further, ssid, connection) = (i.associating, i.associated, i.ssid.clone(), i.connection.clone());
                    i.joining = false;
                    let network = ssid.as_deref().unwrap_or("a network").to_owned();
                    log(format!("{name}: joining {network} failed (reason {reason}): {tries} tries to associate, {}", if further { "one got further" } else { "none got further" }));
                    if tries >= 2 && !further {
                        // Joined again after a reset and failed the same:
                        // not the chip.
                        if let Some((c, at, _)) = self.retrying.take()
                            && Some(&c) == connection.as_ref()
                        {
                            log(format!("{name}: {network} failed the same after the reset: not the chip (the password, most likely)"));
                            if let Some(h) = self.report.heals.get_mut(at) {
                                h.error = Some(format!("{network} still refused the join after the reset: its password is most likely wrong"));
                            }
                            write_report(&self.report);
                            self.not_the_chip.push(c);
                            return;
                        }
                        if connection.as_ref().is_some_and(|c| self.not_the_chip.contains(c)) {
                            log(format!("{name}: {network} failed as before; a reset didn't help it, so not again"));
                            return;
                        }
                        let why = format!("joining {network} failed {tries} times without associating");
                        self.heal(&name, &why);
                    }
                } else if new == DISCONNECTED {
                    self.rejoin(&name, &path);
                }
            }
            Ev::Wpa { source, state, scanning } => {
                let Some(name) = source.name(&self.conn) else { return };
                let tx = self.tx.clone();
                let i = self.iface(&name);
                if let Some(state) = state {
                    match state.as_str() {
                        "associating" if i.joining => i.associating += 1,
                        "associated" | "4way_handshake" | "group_handshake" | "completed" if i.joining => i.associated = true,
                        _ => {}
                    }
                }
                if let Some(on) = scanning
                    && on != (i.scanning.as_ref() == Some(&source))
                {
                    i.scanning = on.then_some(source);
                    i.scan += 1;
                    if on {
                        let (interface, scan) = (name.clone(), i.scan);
                        std::thread::spawn(move || {
                            std::thread::sleep(STUCK_SCAN);
                            let _ = tx.send(Ev::ScanDeadline { interface, scan });
                        });
                    }
                }
            }
            Ev::Bluetooth { hci, target, why } => self.heal_bluetooth(hci, target, why),
            Ev::BluetoothUnbound { address, driver, target, why } => self.heal_unbound_bluetooth(address, driver, target, why),
            Ev::BluetoothBack { hci, target, at } => {
                let back = Target::observe(Path::new("/sys"), Adapter::Bluetooth(hci.clone())).is_ok_and(|now| now.same_hardware(&target)) && bluetooth::answering(&self.conn, &hci);
                if let Some(h) = self.report.heals.iter_mut().rev().find(|h| h.at == at && h.interface == hci) {
                    if back {
                        h.rejoined = Some("Bluetooth is on again".into());
                    } else if h.error.is_none() {
                        h.error = Some("it still doesn't answer after the reset: restarting the computer brings it back".into());
                    }
                }
                log(format!("Bluetooth: {hci} {}", if back { "answers again" } else { "still doesn't answer after its reset" }));
                write_report(&self.report);
            }
            Ev::MemoryCheck { why } => self.check_memory(why),
            Ev::PrepareForSleep { sleeping } => {
                if sleeping {
                    self.check_memory("before sleep");
                } else {
                    self.check_memory("after wake");
                    bluetooth::check_unbound_after(self.tx.clone(), Duration::from_secs(2));
                }
            }
            Ev::ScanDeadline { interface, scan } => {
                let conn = self.conn.clone();
                if self.iface(&interface).stuck_scan(&conn, &interface, scan) {
                    let why = format!("a scan didn't finish in {} s", STUCK_SCAN.as_secs());
                    self.heal(&interface, &why);
                }
            }
        }
    }

    /// The connection a device is joining, and its network's name.
    fn joining(&self, device: &str) -> (Option<OwnedObjectPath>, Option<String>) {
        let Some(active) = prop::<OwnedObjectPath>(&self.conn, NM, device, NM_DEVICE, "ActiveConnection").filter(|p| p.as_str() != "/") else { return (None, None) };
        let connection: Option<OwnedObjectPath> = prop(&self.conn, NM, active.as_str(), NM_ACTIVE, "Connection");
        let ssid: Option<String> = prop(&self.conn, NM, active.as_str(), NM_ACTIVE, "Id");
        (connection, ssid)
    }

    /// Reset `name`'s chip, if its driver recovers so and not too often.
    fn heal(&mut self, name: &str, why: &str) {
        let Some(i) = self.ifaces.get(name) else { return };
        let Some(target) = i.target.clone() else { return };
        let (driver, connection, ssid) = (target.driver().to_owned(), i.connection.clone(), i.ssid.clone());
        let mut heal = Heal { at: now(), interface: name.to_owned(), driver: driver.clone(), why: why.to_owned(), rejoined: None, error: None };
        self.resets.retain(|t| t.elapsed() < Duration::from_secs(3600));
        if !DRIVERS.contains(&driver.as_str()) {
            heal.error = Some(format!("not reset: {driver} isn't known to recover by a reset"));
        } else if self.resets.last().is_some_and(|t| t.elapsed() < MIN_GAP) {
            log(format!("{name}: {why}; reset {} s ago, not again yet", self.resets.last().map_or(0, |t| t.elapsed().as_secs())));
            return;
        } else if self.resets.len() >= PER_HOUR {
            heal.error = Some(format!("not reset: {PER_HOUR} resets in the last hour already"));
        } else {
            log(format!("{name}: {why}; resetting its {driver} device"));
            self.resets.push(Instant::now());
            match reset_device(name, &target) {
                Ok(()) => {
                    let at = self.report.heals.len();
                    let Some(i) = self.ifaces.get_mut(name) else { return };
                    i.scanning = None;
                    i.scan += 1;
                    i.rejoin = connection.map(|c| (c, ssid.clone().unwrap_or_default(), at));
                }
                Err(e) => heal.error = Some(e),
            }
        }
        if let Some(e) = &heal.error {
            log(format!("{name}: {why}; {e}"));
        }
        self.report.heals.push(heal);
        let excess = self.report.heals.len().saturating_sub(20);
        self.report.heals.drain(..excess);
        if let Some(i) = self.ifaces.get_mut(name)
            && let Some((_, _, at)) = &mut i.rejoin
        {
            *at = at.saturating_sub(excess);
        }
        write_report(&self.report);
    }

    /// A reset device is back and free: join what it was joining.
    fn rejoin(&mut self, name: &str, device: &str) {
        let i = self.iface(name);
        let Some((connection, ssid, at)) = i.rejoin.take() else { return };
        let Some(target) = i.target.clone() else { return };
        // A moment for the supplicant to take the interface on.
        std::thread::sleep(Duration::from_secs(3));
        let Some(result) = activate_after_reset(&self.conn, Path::new("/sys"), &target, device, &connection) else { return };
        match result {
            Ok(_) => {
                log(format!("{name}: back after the reset; joining {ssid}"));
                self.retrying = Some((connection, at, ssid));
            }
            Err(e) => log(format!("{name}: back after the reset; couldn't join {ssid} again: {e}")),
        }
        write_report(&self.report);
    }
}

fn activate_after_reset(conn: &Connection, sys: &Path, target: &Target, device: &str, connection: &OwnedObjectPath) -> Option<zbus::Result<()>> {
    let Adapter::Wifi(name) = target.adapter() else { return None };
    // The disconnect that scheduled the retry may be several seconds
    // old. NetworkManager can already be joining a different profile.
    let reply = conn.call_method(Some(NM), device, Some(PROPS), "GetAll", &(NM_DEVICE,)).ok()?;
    let mut current = reply.body().deserialize::<HashMap<String, OwnedValue>>().ok()?;
    if u32::try_from(current.remove("DeviceType")?).ok()? != 2
        || String::try_from(current.remove("Interface")?).ok()? != *name
        || u32::try_from(current.remove("State")?).ok()? != DISCONNECTED
        || OwnedObjectPath::try_from(current.remove("ActiveConnection")?).ok()?.as_str() != "/"
        || wifi(sys, name).as_ref() != Some(target)
    {
        return None;
    }
    let dev = zvariant::ObjectPath::try_from(device).ok()?;
    let none = zvariant::ObjectPath::from_static_str_unchecked("/");
    Some(conn.call_method(Some(NM), NM_PATH, Some(NM), "ActivateConnection", &(connection.as_ref(), dev, none)).map(|_| ()))
}

/// Hear NetworkManager's, wpa_supplicant's, and logind's signals, onto `tx`.
fn listen(conn: &Connection, tx: mpsc::Sender<Ev>) -> zbus::Result<()> {
    let rules = [
        format!("type='signal',sender='{NM}',interface='{NM_DEVICE}',member='StateChanged'"),
        format!("type='signal',sender='{WPA}',interface='{PROPS}',member='PropertiesChanged',arg0='{WPA_IFACE}'"),
        format!("type='signal',sender='{LOGIN1}',interface='{LOGIN1_MANAGER}',member='PrepareForSleep'"),
    ];
    for rule in &rules {
        conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "AddMatch", &(rule.as_str(),))?;
    }
    for msg in zbus::blocking::MessageIterator::from(conn) {
        let Ok(msg) = msg else { continue };
        let h = msg.header();
        if h.message_type() != zbus::message::Type::Signal {
            continue;
        }
        let (Some(path), Some(member)) = (h.path().map(|p| p.to_string()), h.member().map(|m| m.to_string())) else { continue };
        let ev = match member.as_str() {
            "StateChanged" => msg.body().deserialize::<(u32, u32, u32)>().ok().map(|(new, old, reason)| Ev::Nm { path, new, old, reason }),
            "PropertiesChanged" => msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>().ok().and_then(|(iface, changed, _)| {
                if iface != WPA_IFACE {
                    return None;
                }
                let state = changed.get("State").and_then(|v| String::try_from(v.try_clone().ok()?).ok());
                let scanning = changed.get("Scanning").and_then(|v| bool::try_from(v).ok());
                let source = Supplicant { owner: h.sender()?.to_string(), path };
                (state.is_some() || scanning.is_some()).then_some(Ev::Wpa { source, state, scanning })
            }),
            "PrepareForSleep" => msg.body().deserialize::<bool>().ok().map(|sleeping| Ev::PrepareForSleep { sleeping }),
            _ => None,
        };
        if let Some(ev) = ev
            && tx.send(ev).is_err()
        {
            break;
        }
    }
    Ok(())
}

/// Its source's fingerprint (build.rs), where Olo Doctor finds it in the
/// file without running it: the installed copy is out of date when its
/// differs from the new build's, not whenever their bytes do.
#[used]
pub static SOURCE: &str = concat!("olo-wifi-heal source ", env!("OLO_HEAL_SOURCE"), ";");

fn main() {
    olo_crash::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--status") {
        println!("{}", std::fs::read_to_string(REPORT).unwrap_or_else(|_| "{\"heals\":[]}".into()));
        return;
    }
    let conn = match Connection::system() {
        Ok(c) => c,
        Err(e) => {
            log(format!("no system bus: {e}"));
            std::process::exit(1);
        }
    };
    let report: Report = std::fs::read_to_string(REPORT).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let listener = conn.clone();
    let ltx = tx.clone();
    std::thread::Builder::new()
        .name("listen".into())
        .spawn(move || {
            if let Err(e) = listen(&listener, ltx) {
                log(format!("listening: {e}"));
            }
            std::process::exit(1);
        })
        .expect("spawn");
    // Bluetooth: the kernel's messages, BlueZ's adapters, and unbound PCI devices.
    bluetooth::watch(tx.clone());
    bluetooth::check_at_start(conn.clone(), tx.clone());
    // Memory: proactive high-order compaction via PSI + 30-min fallback so PCIe
    // drivers don't hit -ENOMEM on probe/reset.
    memory::watch(tx.clone());
    let mut healer = Healer { conn, tx, ifaces: HashMap::new(), resets: Vec::new(), bt_resets: Vec::new(), compactor: memory::Compactor::default(), report, not_the_chip: Vec::new(), retrying: None };
    log(format!("watching Wi-Fi (resets {} when a join or scan sticks), Bluetooth (resets a stuck or unbound controller), and contiguous memory", DRIVERS.join(", ")));
    for ev in rx {
        healer.handle(ev);
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_reset_excludes_other_resets_and_wont_bind_a_replacement() {
        use std::{fs, os::unix::fs::symlink};

        let root = crate::test_dir::new("wifi-replug-");
        let sys = root.path();
        let interface = sys.join("class/net/wlan0");
        let device = sys.join("devices/0000:03:00.0");
        let driver = sys.join("bus/pci/drivers/brcmfmac");
        for path in [&interface, &device, &driver] {
            fs::create_dir_all(path).unwrap();
        }
        symlink(&device, interface.join("device")).unwrap();
        symlink(&driver, device.join("driver")).unwrap();
        fs::write(driver.join("unbind"), "").unwrap();
        fs::write(driver.join("bind"), "").unwrap();

        let scan = wifi(sys, "wlan0").unwrap();
        let repair = scan.begin(sys).unwrap();
        assert_eq!(fs::read_to_string(driver.join("unbind")).unwrap(), "0000:03:00.0");
        fs::remove_file(device.join("driver")).unwrap();
        assert!(matches!(scan.begin(sys), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        assert!(matches!(Target::observe(sys, Adapter::UnboundPci(scan.id().into())), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));

        // The port was reused during the two-second pause. Even an unbound
        // replacement at the same address must stay untouched.
        fs::rename(&device, sys.join("old")).unwrap();
        fs::create_dir(&device).unwrap();
        fs::write(device.join("reset"), "").unwrap();
        assert!(repair.reset_if_available(|_| panic!()).is_err());
        assert!(repair.bind().is_err());
        drop(repair);
        assert!(fs::read(device.join("reset")).unwrap().is_empty());
        assert!(fs::read(driver.join("bind")).unwrap().is_empty());

        // A delayed scan deadline carries the old identity even if both
        // adapters used the same recoverable driver.
        fs::write(driver.join("unbind"), "").unwrap();
        symlink(&driver, device.join("driver")).unwrap();
        assert!(scan.begin(sys).is_err());
        assert!(fs::read(driver.join("unbind")).unwrap().is_empty());
        let current = wifi(sys, "wlan0").unwrap();
        let repair = current.begin(sys).unwrap();
        fs::remove_file(device.join("driver")).unwrap();
        // The driver module was unloaded and loaded again during recovery.
        fs::rename(&driver, sys.join("old-driver")).unwrap();
        fs::create_dir(&driver).unwrap();
        fs::write(driver.join("bind"), "").unwrap();
        assert!(repair.bind().is_err());
        assert!(fs::read(driver.join("bind")).unwrap().is_empty());
    }

    #[test]
    fn a_delayed_scan_reset_requires_the_same_supplicant_to_still_be_scanning() {
        use std::sync::{Arc, Mutex};
        use zbus::blocking::connection::Builder;

        const IFACE: &str = "/fi/w1/wpa_supplicant1/Interfaces/0";
        struct Radio(Arc<Mutex<(&'static str, bool)>>);
        #[zbus::interface(name = "fi.w1.wpa_supplicant1.Interface")]
        impl Radio {
            #[zbus(property)]
            fn ifname(&self) -> &'static str {
                self.0.lock().unwrap().0
            }
            #[zbus(property)]
            fn scanning(&self) -> bool {
                self.0.lock().unwrap().1
            }
        }
        struct Names(Arc<Mutex<&'static str>>);
        #[zbus::interface(name = "org.freedesktop.DBus")]
        impl Names {
            fn get_name_owner(&self, name: &str) -> String {
                assert_eq!(name, WPA);
                self.0.lock().unwrap().to_string()
            }
        }
        let owner = Arc::new(Mutex::new(":1.40"));
        let names = Names(owner.clone());
        let current = Arc::new(Mutex::new(("wlan0", true)));
        let radio = Radio(current.clone());
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p().serve_at(IFACE, radio).unwrap().serve_at("/org/freedesktop/DBus", names).unwrap().build().unwrap()
        });
        let client = Builder::async_io_unix_stream(b).p2p().method_timeout(Duration::from_secs(5)).build().unwrap();
        let _server = server.join().unwrap();
        let deadline = |path: &str| Iface { scan: 7, scanning: Some(Supplicant { owner: ":1.40".into(), path: path.into() }), ..Default::default() };
        let mut waiting = deadline(IFACE);
        assert!(!waiting.stuck_scan(&client, "wlan0", 6));
        assert!(waiting.stuck_scan(&client, "wlan0", 7));
        // The final signal can be late even though the service has finished.
        *current.lock().unwrap() = ("wlan0", false);
        assert!(!deadline(IFACE).stuck_scan(&client, "wlan0", 7));
        *current.lock().unwrap() = ("wlan1", true);
        assert!(!deadline(IFACE).stuck_scan(&client, "wlan0", 7));
        assert!(!deadline("/gone").stuck_scan(&client, "wlan0", 7));
        // Losing the public name need not close the old connection.
        // It still answers every property request with the old state.
        *current.lock().unwrap() = ("wlan0", true);
        *owner.lock().unwrap() = ":1.41";
        assert_eq!(prop::<bool>(&client, ":1.40", IFACE, WPA_IFACE, "Scanning"), Some(true));
        assert!(!deadline(IFACE).stuck_scan(&client, "wlan0", 7));
    }

    #[test]
    fn delayed_wifi_rejoin_leaves_a_new_connection_alone() {
        use std::{
            fs,
            os::unix::fs::symlink,
            sync::{Arc, Mutex},
        };
        use zbus::blocking::connection::Builder;

        const DEVICE: &str = "/org/freedesktop/NetworkManager/Devices/4";
        struct Device(Arc<Mutex<(u32, OwnedObjectPath)>>);
        #[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
        impl Device {
            #[zbus(property)]
            fn device_type(&self) -> u32 {
                2
            }
            #[zbus(property)]
            fn interface(&self) -> &'static str {
                "wlan0"
            }
            #[zbus(property)]
            fn state(&self) -> u32 {
                self.0.lock().unwrap().0
            }
            #[zbus(property)]
            fn active_connection(&self) -> OwnedObjectPath {
                self.0.lock().unwrap().1.clone()
            }
        }

        struct Manager(mpsc::Sender<(OwnedObjectPath, OwnedObjectPath)>);
        #[zbus::interface(name = "org.freedesktop.NetworkManager")]
        impl Manager {
            fn activate_connection(&self, connection: OwnedObjectPath, device: OwnedObjectPath, specific: OwnedObjectPath) -> OwnedObjectPath {
                assert_eq!(specific.as_str(), "/");
                self.0.send((connection, device)).unwrap();
                OwnedObjectPath::try_from("/active/1").unwrap()
            }
        }

        let root = crate::test_dir::new("wifi-retry-");
        let sys = root.path();
        for dir in ["bus/drivers/brcmfmac", "devices/chip", "class/net/wlan0"] {
            fs::create_dir_all(sys.join(dir)).unwrap();
        }
        symlink(sys.join("devices/chip"), sys.join("class/net/wlan0/device")).unwrap();
        symlink(sys.join("bus/drivers/brcmfmac"), sys.join("devices/chip/driver")).unwrap();
        let target = wifi(sys, "wlan0").unwrap();
        let profile = OwnedObjectPath::try_from("/settings/old").unwrap();
        let now = Arc::new(Mutex::new((DISCONNECTED, OwnedObjectPath::try_from("/").unwrap())));
        let device = Device(now.clone());
        let (tx, calls) = mpsc::channel();
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p().serve_at(NM_PATH, Manager(tx)).unwrap().serve_at(DEVICE, device).unwrap().build().unwrap()
        });
        let client = Builder::async_io_unix_stream(b).p2p().method_timeout(Duration::from_secs(5)).build().unwrap();
        let _server = server.join().unwrap();
        let retry = || {
            if let Some(result) = activate_after_reset(&client, sys, &target, DEVICE, &profile) {
                result.unwrap();
            }
        };
        retry();
        assert_eq!(calls.try_recv().unwrap(), (profile.clone(), OwnedObjectPath::try_from(DEVICE).unwrap()));

        // The same adapter can be busy again by the time the delay ends.
        for (state, active) in [(PREPARE, "/"), (DISCONNECTED, "/active/2"), (ACTIVATED, "/active/2")] {
            *now.lock().unwrap() = (state, OwnedObjectPath::try_from(active).unwrap());
            retry();
        }
        assert!(calls.try_recv().is_err(), "the earlier profile displaced a new join");
        *now.lock().unwrap() = (DISCONNECTED, OwnedObjectPath::try_from("/").unwrap());
        fs::rename(sys.join("devices/chip"), sys.join("devices/removed")).unwrap();
        fs::create_dir(sys.join("devices/chip")).unwrap();
        symlink(sys.join("bus/drivers/brcmfmac"), sys.join("devices/chip/driver")).unwrap();
        retry();
        assert!(calls.try_recv().is_err(), "the replacement was given the previous profile");
    }

    #[test]
    fn heals_read_back() {
        let r = Report {
            heals: vec![Heal { at: 1, interface: "wld0".into(), driver: "brcmfmac".into(), why: "x".into(), rejoined: Some("Home Wi-Fi".into()), error: None }],
            compactions: 2,
            last_compaction: Some(99),
        };
        let back: Report = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back.heals, r.heals);
        assert_eq!((back.compactions, back.last_compaction), (2, Some(99)));
        // Older reports without compaction fields still read cleanly.
        let old: Report = serde_json::from_str(r#"{"heals":[]}"#).unwrap();
        assert_eq!((old.compactions, old.last_compaction), (0, None));
    }

    #[test]
    fn report_path_is_world_readable_runtime() {
        assert!(Path::new(REPORT).starts_with("/run"));
    }
}

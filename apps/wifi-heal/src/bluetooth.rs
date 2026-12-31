//! Bluetooth's half of the healer. A controller that has stopped answering
//! is reset: its driver unbound, the device itself reset where it can be
//! (a PCI function reset), and bound again; BlueZ takes the new controller
//! up as it was (Ben, 2026-11-09: AirPods "just hang on connecting…".
//! Intel's PCIe Bluetooth, `btintel_pcie`, had failed every command since
//! the morning: "Bluetooth: hci0: sending frame failed (-19)", ENODEV;
//! turning it off and on through rfkill didn't bring it back, as its
//! driver couldn't even send the reset).
//!
//! And again on 2026-12-01, another way: "Bluetooth: hci0: Failed to get
//! mac access: (-62)", then for every frame "Timeout (500 ms) on tx
//! completion", "Failed to send frame (-62)", "sending frame failed
//! (-62)", ETIME, once each time something was asked of it, which was
//! every forty to sixty seconds: his phone "won't connect again after
//! being away overnight", and Phone asked whether it was nearby. None of
//! it was a sign here (only ENODEV was, and three a minute), so nothing
//! was reset for two hours.
//!
//! What says so, as it happens (nothing polled): the kernel's own messages
//! (`/dev/kmsg`, read as they come), a controller failing to send (no
//! such device, or a time-out), a command timing out, its driver unable
//! to reach it, a hardware error: three within
//! three minutes, each failure counted once however many lines its driver
//! writes of it; or a Bluetooth PCI driver probe failing with `-12`
//! (`ENOMEM`, leaving the controller unbound: 2026-12-02, after memory
//! fragmented to 0 contiguous 4 MiB blocks). And, at
//! start (and after wake from sleep), BlueZ's adapter powered while its
//! power state says off (or the other way round), as a dead controller
//! looks to it, seen twice five seconds apart (not a change under way),
//! plus any PCI Bluetooth controller left with no bound driver. The
//! kernel's messages from before start count only if they're from the
//! last ten minutes.

use std::{collections::HashMap, io::Read as _, path::Path, sync::mpsc, time::Duration};

use zbus::blocking::Connection;

use crate::{
    Ev,
    driver::{Adapter, Target},
    memory,
};

/// Failures within this window, this many, and it has stopped answering.
/// (A minute once: a controller asked something every forty seconds
/// failed for hours and never three times in one.)
const WINDOW_US: u64 = 180_000_000;
const FAILURES: usize = 3;
/// Messages from before the healer started that still count.
const RECENT_US: u64 = 600_000_000;

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";

/// The controller a kernel message says failed, and how, if it says so:
/// "Bluetooth: hci0: sending frame failed (-19)". One sign a failure: of
/// what a driver writes beside the kernel's own word for a frame not
/// sent ("Timeout (500 ms) on tx completion", "Failed to send frame
/// (-62)"), only the kernel's counts, so three signs are three failures.
pub fn failure(message: &str) -> Option<(String, &'static str)> {
    let rest = message.strip_prefix("Bluetooth: ")?;
    let (hci, what) = rest.split_once(": ")?;
    if !hci.strip_prefix("hci").is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let how = if what.contains("(-19)") || what.contains("failed: -19") {
        "it failed to send to the controller (no such device)"
    } else if what.starts_with("sending frame failed (-62)") || what.starts_with("sending frame failed (-110)") {
        // (ETIME, ETIMEDOUT. A send that fails another way, busy or shut
        // down as the computer goes to sleep and wakes, is no sign.)
        "it failed to send to the controller (timed out)"
    } else if what.starts_with("Failed to get mac access") {
        "its driver couldn't reach the controller"
    } else if what.contains("tx timeout") {
        "a command to the controller timed out"
    } else if what.starts_with("Hardware error") {
        "the controller reported a hardware error"
    } else if what.contains("HCI reset during shutdown failed") {
        "the controller didn't take a reset"
    } else {
        return None;
    };
    Some((hci.to_owned(), how))
}

/// A Bluetooth PCI driver probe that failed with `-ENOMEM` (`-12`), e.g.:
/// `btintel_pcie 0000:00:14.7: probe with driver btintel_pcie failed with error -12`.
/// Returns `(pci_address, driver)`.
pub fn probe_oom(message: &str) -> Option<(String, String)> {
    let (head, rest) = message.split_once(": probe with driver ")?;
    let (driver, addr) = head.split_once(' ')?;
    let (probed_driver, err) = rest.split_once(" failed with error ")?;
    if err.trim() != "-12" || driver != probed_driver {
        return None;
    }
    if !driver.starts_with("bt") || !looks_like_pci_addr(addr) {
        return None;
    }
    Some((addr.to_owned(), driver.to_owned()))
}

fn looks_like_pci_addr(s: &str) -> bool {
    let bytes = s.as_bytes();
    // Standard PCI BDF: DDDD:BB:DD.F (12 bytes), e.g. 0000:00:14.7.
    bytes.len() == 12 && bytes[4] == b':' && bytes[7] == b':' && bytes[10] == b'.' && bytes.iter().enumerate().all(|(i, b)| matches!(i, 4 | 7 | 10) || b.is_ascii_hexdigit())
}

fn read_hex(path: &Path) -> Option<u32> {
    let s = std::fs::read_to_string(path).ok()?;
    u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

/// Whether the PCI device at `device_dir` is a Bluetooth controller
/// (PCI base class 0x0d Wireless Controller, subclass 0x11 Bluetooth).
pub fn is_pci_bluetooth(device_dir: &Path) -> bool {
    read_hex(&device_dir.join("class")).is_some_and(|c| (c >> 8) == 0x0d11)
}

/// Candidate loaded PCI driver for an unbound PCI Bluetooth device.
pub fn pci_bluetooth_driver(sys_root: &Path, device_dir: &Path) -> Option<String> {
    let vendor = read_hex(&device_dir.join("vendor"))?;
    let name = match vendor {
        0x8086 => "btintel_pcie",
        _ => return None,
    };
    sys_root.join("bus/pci/drivers").join(name).is_dir().then(|| name.to_owned())
}

/// PCI Bluetooth controllers under `sys_root` that currently have no driver
/// bound, paired with their loaded driver name (`(address, driver)`).
pub fn unbound_pci_controllers_in(sys_root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(sys_root.join("bus/pci/devices")).into_iter().flatten().flatten() {
        let dir = entry.path();
        if !is_pci_bluetooth(&dir) || dir.join("driver").exists() {
            continue;
        }
        let Some(driver) = pci_bluetooth_driver(sys_root, &dir) else { continue };
        out.push((entry.file_name().to_string_lossy().into_owned(), driver));
    }
    out.sort();
    out
}

/// The `hci*` name exposed by a bound PCI Bluetooth device, if present yet.
pub fn hci_of_pci(device_dir: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(device_dir.join("bluetooth"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("hci") && !n.contains(':'))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// One kmsg record's time (µs since boot) and message.
fn record(text: &str) -> Option<(u64, &str)> {
    let (head, message) = text.split_once(';')?;
    let at = head.split(',').nth(2)?.parse().ok()?;
    Some((at, message.lines().next().unwrap_or_default()))
}

fn monotonic_us() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: into our timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000
}

/// A controller failed at `at` (µs since boot), after `times`: whether
/// it has stopped answering by that, [`FAILURES`] within [`WINDOW_US`]
/// (and they are counted from nothing again).
fn stopped(times: &mut Vec<u64>, at: u64) -> bool {
    times.retain(|t| at.saturating_sub(*t) < WINDOW_US);
    times.push(at);
    let stopped = times.len() >= FAILURES;
    if stopped {
        times.clear();
    }
    stopped
}

/// A line naming hci0 from before startup could belong to an earlier
/// controller. The udev database records initialization in boot-relative
/// microseconds. Without that evidence the old line is diagnostic only.
fn observed(sys: &Path, udev: &Path, adapter: Adapter, at: u64, started: u64) -> Option<Target> {
    let target = Target::observe(sys, adapter).ok()?;
    let key = match target.adapter() {
        Adapter::Bluetooth(name) => format!("+bluetooth:{name}"),
        Adapter::UnboundPci(addr) => format!("+pci:{addr}"),
        Adapter::Wifi(_) => return None,
    };
    let initialized = std::fs::read_to_string(udev.join(key)).ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("I:")?.parse::<u64>().ok())).filter(|v| *v != 0);
    if initialized.map_or(at < started, |t| at < t) {
        return None;
    }
    Some(target)
}

#[derive(Default)]
struct Failures(HashMap<String, (Option<Target>, Vec<u64>)>);

impl Failures {
    fn event(&mut self, sys: &Path, udev: &Path, message: &str, at: u64, started: u64) -> Option<Ev> {
        if at.saturating_add(RECENT_US) < started {
            return None;
        }
        if let Some((address, driver)) = probe_oom(message) {
            let Some(target) = observed(sys, udev, Adapter::UnboundPci(address.clone()), at, started) else {
                if at < started {
                    crate::log(format!("Bluetooth: earlier probe failure does not establish a current unbound controller: {message}"));
                }
                return None;
            };
            if target.driver() != driver {
                return None;
            }
            return Some(Ev::BluetoothUnbound { address, driver, target, why: format!("driver probe ran out of contiguous memory: \"{message}\"") });
        }
        let (hci, how) = failure(message)?;
        let target = observed(sys, udev, Adapter::Bluetooth(hci.clone()), at, started);
        let (previous, times) = self.0.entry(hci.clone()).or_default();
        if *previous != target {
            times.clear();
            previous.clone_from(&target);
        }
        if !stopped(times, at) {
            return None;
        }
        let Some(target) = target else {
            crate::log(format!("Bluetooth: {hci} failures could not be matched to the current controller: {message}"));
            return None;
        };
        Some(Ev::Bluetooth { hci, target, why: format!("{how}: \"{message}\"") })
    }
}

/// Follow the kernel's messages for controllers failing (on a thread of
/// its own): `Ev::Bluetooth` for one that failed often enough.
pub fn watch(tx: mpsc::Sender<Ev>) {
    std::thread::Builder::new()
        .name("kmsg".into())
        .spawn(move || {
            let mut kmsg = match std::fs::File::open("/dev/kmsg") {
                Ok(f) => f,
                Err(e) => {
                    crate::log(format!("Bluetooth: the kernel's messages can't be read ({e}): controllers aren't watched"));
                    return;
                }
            };
            let started = monotonic_us();
            let mut seen = Failures::default();
            let mut buf = vec![0u8; 8192];
            loop {
                // (One record a read; EPIPE: some were overwritten, read on.)
                let n = match kmsg.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
                    Err(e) => {
                        crate::log(format!("Bluetooth: reading the kernel's messages: {e}"));
                        return;
                    }
                };
                let text = String::from_utf8_lossy(&buf[..n]);
                let Some((at, message)) = record(&text) else { continue };
                if let Some(event) = seen.event(Path::new("/sys"), Path::new("/run/udev/data"), message, at, started)
                    && tx.send(event).is_err()
                {
                    return;
                }
            }
        })
        .expect("spawn");
}

/// BlueZ's adapters whose Powered and PowerState disagree (a controller
/// that doesn't answer), by their hci name.
pub fn disagreeing(conn: &Connection) -> Vec<String> {
    let Ok(reply) = conn.call_method(Some(BLUEZ), "/", Some("org.freedesktop.DBus.ObjectManager"), "GetManagedObjects", &()) else { return Vec::new() };
    type Objects = HashMap<zvariant::OwnedObjectPath, HashMap<String, HashMap<String, zvariant::OwnedValue>>>;
    let Ok(objects) = reply.body().deserialize::<Objects>() else { return Vec::new() };
    let mut out = Vec::new();
    for (path, ifaces) in objects {
        let Some(a) = ifaces.get(ADAPTER) else { continue };
        let powered = a.get("Powered").and_then(|v| bool::try_from(v.clone()).ok());
        let state = a.get("PowerState").and_then(|v| String::try_from(v.clone()).ok());
        if let (Some(p), Some(s)) = (powered, state)
            && ((p && s == "off") || (!p && s == "on"))
        {
            out.push(path.as_str().rsplit('/').next().unwrap_or_default().to_owned());
        }
    }
    out
}

/// After start: adapters that disagree now and still do five seconds on, plus
/// any PCI Bluetooth controller left unbound (e.g. after a failed `-ENOMEM`
/// reset or resume probe).
pub fn check_at_start(conn: Connection, tx: mpsc::Sender<Ev>) {
    std::thread::spawn(move || {
        for (address, driver) in unbound_pci_controllers_in(Path::new("/sys")) {
            if let Ok(target) = Target::observe(Path::new("/sys"), Adapter::UnboundPci(address.clone())) {
                let _ = tx.send(Ev::BluetoothUnbound { address, driver, target, why: "PCI Bluetooth controller has no bound driver".into() });
            }
        }
        let first: HashMap<_, _> = disagreeing(&conn).into_iter().filter_map(|hci| Target::observe(Path::new("/sys"), Adapter::Bluetooth(hci.clone())).ok().map(|target| (hci, target))).collect();
        if first.is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_secs(5));
        for hci in disagreeing(&conn) {
            let Some(target) = first.get(&hci).cloned() else { continue };
            let _ = tx.send(Ev::Bluetooth { hci, target, why: "BlueZ has it powered and its power off (or the other way round): it doesn't answer".into() });
        }
    });
}

/// Check after `delay` for any PCI Bluetooth controller left unbound (used
/// after wake from sleep).
pub fn check_unbound_after(tx: mpsc::Sender<Ev>, delay: Duration) {
    std::thread::spawn(move || {
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        for (address, driver) in unbound_pci_controllers_in(Path::new("/sys")) {
            if let Ok(target) = Target::observe(Path::new("/sys"), Adapter::UnboundPci(address.clone())) {
                let _ = tx.send(Ev::BluetoothUnbound { address, driver, target, why: "PCI Bluetooth controller was left unbound after wake".into() });
            }
        }
    });
}

/// Start only the controller that produced the failures.
pub fn reset(target: &Target) -> Result<memory::ReclaimLevel, String> {
    let id = target.id();
    let reset = target.begin(Path::new("/sys")).map_err(|e| format!("starting {id}: {e}"))?;
    if target.was_bound() {
        std::thread::sleep(Duration::from_millis(500));
    }
    reset.reset_if_available(|e| crate::log(format!("Bluetooth: {id}'s reset: {e} (bound again as it is)"))).map_err(|e| format!("resetting {id}: {e}"))?;
    std::thread::sleep(Duration::from_millis(500));
    memory::bind_with_reclaim(&reset).map_err(|e| format!("binding {id}: {e}"))
}

/// A recovered controller no longer needs its queued repair.
pub fn rebind_pci(target: &Target) -> Result<Option<(Option<String>, memory::ReclaimLevel)>, String> {
    let device = target.device();
    if device.join("driver").try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let level = reset(target)?;
    // Give the kernel a short moment to register the hci* device under sysfs.
    let mut hci = hci_of_pci(device);
    for _ in 0..20 {
        if hci.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        hci = hci_of_pci(device);
    }
    Ok(Some((hci, level)))
}

/// Whether BlueZ has controller `hci` powered and on (after a reset).
pub fn answering(conn: &Connection, hci: &str) -> bool {
    let path = format!("/org/bluez/{hci}");
    let get = |name: &str| {
        conn.call_method(Some(BLUEZ), path.as_str(), Some("org.freedesktop.DBus.Properties"), "Get", &(ADAPTER, name)).ok().and_then(|r| r.body().deserialize::<zvariant::OwnedValue>().ok())
    };
    let powered = get("Powered").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
    let state = get("PowerState").and_then(|v| String::try_from(v).ok()).unwrap_or_default();
    powered && state == "on"
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's words for a controller that stopped answering (as on
    /// 2026-11-09), and others that aren't.
    #[test]
    fn failures_are_told_apart() {
        assert_eq!(failure("Bluetooth: hci0: sending frame failed (-19)").map(|f| f.0), Some("hci0".into()));
        assert!(failure("Bluetooth: hci0: Opcode 0x2042 failed: -19").is_some());
        assert!(failure("Bluetooth: hci1: command 0x0c03 tx timeout").is_some());
        assert!(failure("Bluetooth: hci0: Hardware error 0x0c").is_some());
        assert!(failure("Bluetooth: hci0: HCI reset during shutdown failed").is_some());
        // (As on 2026-12-01: its transport timing out. What the driver
        // writes beside the kernel's word is the same failure, not two more.)
        assert!(failure("Bluetooth: hci0: Failed to get mac access: (-62)").is_some());
        assert!(failure("Bluetooth: hci0: sending frame failed (-62)").is_some_and(|f| f.1.contains("timed out")));
        assert!(failure("Bluetooth: hci0: Timeout (500 ms) on tx completion").is_none());
        assert!(failure("Bluetooth: hci0: Failed to send frame (-62)").is_none());
        assert!(failure("Bluetooth: hci0: sending frame failed (-108)").is_none(), "shut down for sleep: not a controller that stopped");
        assert!(failure("Bluetooth: hci0: Firmware loaded").is_none());
        assert!(failure("Bluetooth: BNEP (Ethernet Emulation) ver 1.3").is_none());
        assert!(failure("usb 3-10: new full-speed USB device").is_none());
        assert_eq!(record("6,1234,98765432,-;Bluetooth: hci0: sending frame failed (-19)\n SUBSYSTEM=pci"), Some((98765432, "Bluetooth: hci0: sending frame failed (-19)")));
    }

    /// A controller asked something only now and then has stopped
    /// answering all the same: 2026-12-01's failed once every forty to
    /// sixty seconds, as often as it was asked, for two hours, and was
    /// never reset, there never being three failures in one minute.
    #[test]
    fn a_controller_failing_each_time_it_is_asked_has_stopped() {
        // (The kernel's own times that day, seconds: 12:02:21, 12:03:03, 12:04:03.)
        let s = |secs: u64| secs * 1_000_000;
        let mut times = Vec::new();
        assert!(!stopped(&mut times, s(0)));
        assert!(!stopped(&mut times, s(42)));
        assert!(stopped(&mut times, s(102)), "three in two minutes, each as it was asked");
        // One now and then, minutes apart, is not: counted from nothing each time.
        let mut times = Vec::new();
        for at in [0, 200, 400, 600] {
            assert!(!stopped(&mut times, s(at)), "at {at} s");
        }
    }

    #[test]
    fn replay_and_live_failures_must_belong_to_the_same_controller() {
        use std::{fs, os::unix::fs::symlink};

        let root = crate::test_dir::new("bluetooth-replay-");
        let sys = root.path().join("sys");
        let hci = sys.join("class/bluetooth/hci0");
        let device = sys.join("devices/1-4");
        let driver = sys.join("bus/usb/drivers/btusb");
        let udev = root.path().join("udev");
        for path in [&hci, &device, &driver, &udev] {
            fs::create_dir_all(path).unwrap();
        }
        symlink(&device, hci.join("device")).unwrap();
        symlink(&driver, device.join("driver")).unwrap();
        fs::write(driver.join("unbind"), "").unwrap();
        let mut failures = Failures::default();
        let mut event = |at| failures.event(&sys, &udev, "Bluetooth: hci0: sending frame failed (-19)", at, 100);
        let record = udev.join("+bluetooth:hci0");
        // No record, then a previously used controller name.
        for t in 1..=3 {
            assert!(event(t).is_none());
        }
        fs::write(&record, "I:20\n").unwrap();
        for t in 4..=6 {
            assert!(event(t).is_none());
        }
        // Three pre-start failures since initialization are actionable.
        assert!(event(21).is_none());
        assert!(event(22).is_none());
        let Some(Ev::Bluetooth { target, .. }) = event(23) else { panic!("lost verified history") };

        assert!(event(101).is_none());
        assert!(event(102).is_none());
        fs::rename(&device, sys.join("old")).unwrap();
        fs::create_dir(&device).unwrap();
        symlink(&driver, device.join("driver")).unwrap();
        fs::write(record, "I:103\n").unwrap();
        assert!(target.begin(&sys).is_err());
        assert!(fs::read(driver.join("unbind")).unwrap().is_empty());
        assert!(event(104).is_none());
        assert!(event(105).is_none());
        assert!(matches!(event(106), Some(Ev::Bluetooth { .. })));
    }

    /// Failed Bluetooth PCI driver probe (`-ENOMEM`, 2026-12-02) is recognized
    /// while other errors and non-Bluetooth PCI drivers are ignored.
    #[test]
    fn pci_probe_oom_and_unbound_bluetooth_detected() {
        assert_eq!(probe_oom("btintel_pcie 0000:00:14.7: probe with driver btintel_pcie failed with error -12"), Some(("0000:00:14.7".into(), "btintel_pcie".into())));
        assert_eq!(probe_oom("btintel_pcie 0000:00:14.7: probe with driver btintel_pcie failed with error -19"), None);
        assert_eq!(probe_oom("iwlwifi 0000:00:14.3: probe with driver iwlwifi failed with error -12"), None);

        let scratch = crate::test_dir::new("olo-wifi-heal-bt-");
        let root = scratch.path();
        let drv = root.join("bus/pci/drivers/btintel_pcie");
        std::fs::create_dir_all(&drv).unwrap();
        // Unbound Intel PCI Bluetooth controller -> detected.
        let bt = root.join("bus/pci/devices/0000:00:14.7");
        std::fs::create_dir_all(&bt).unwrap();
        std::fs::write(bt.join("class"), "0x0d1100\n").unwrap();
        std::fs::write(bt.join("vendor"), "0x8086\n").unwrap();
        // Unbound Wi-Fi controller -> ignored.
        let wifi = root.join("bus/pci/devices/0000:00:14.3");
        std::fs::create_dir_all(&wifi).unwrap();
        std::fs::write(wifi.join("class"), "0x028000\n").unwrap();
        std::fs::write(wifi.join("vendor"), "0x8086\n").unwrap();
        assert_eq!(unbound_pci_controllers_in(root), vec![("0000:00:14.7".into(), "btintel_pcie".into())]);
        // Once bound, no longer reported as unbound.
        std::os::unix::fs::symlink(&drv, bt.join("driver")).unwrap();
        assert!(unbound_pci_controllers_in(root).is_empty());
    }
}

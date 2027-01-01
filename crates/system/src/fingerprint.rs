//! Fingerprint verification and enrolment through fprintd (Touch ID on Apple silicon),
//! over D-Bus. `verify` blocks until a match, a failure or [`Stop`]: run it
//! on its own thread and listen to the events it reports.

use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use zbus::blocking::Proxy;

use crate::{Result, bus};

const DEST: &str = "net.reactivated.Fprint";
const DEVICE: &str = "net.reactivated.Fprint.Device";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The sensor is listening ("press" or "swipe").
    Ready {
        swipe: bool,
    },
    /// A bad read: say this and keep listening.
    Retry(String),
    /// A finger that isn't enrolled; still listening.
    NoMatch,
    Match,
    /// The sensor gave up (unplugged, an error); stop offering it.
    Failed(String),
}

/// Stops a running [`verify`] (when the password got there first).
#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
        // Wake verify: stopping the scan makes fprintd report and return.
        if let Ok(dev) = device() {
            let _ = dev.call_method("VerifyStop", &());
        }
    }

    /// Mark it stopped without telling fprintd.
    pub fn stop_flag(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped()
    }

    fn stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// fprintd's bus: the system bus, or (debug builds) a test's own
/// (`OLO_FPRINT_BUS`, an address, as `OLO_FACE_BUS` is the face
/// service's: the `fake-readers` example stands in there).
fn conn() -> Result<&'static zbus::blocking::Connection> {
    if cfg!(debug_assertions)
        && let Ok(address) = std::env::var("OLO_FPRINT_BUS")
        && !address.is_empty()
    {
        static TEST: std::sync::OnceLock<zbus::blocking::Connection> = std::sync::OnceLock::new();
        if let Some(c) = TEST.get() {
            return Ok(c);
        }
        let c = zbus::blocking::connection::Builder::address(address.as_str())?.build()?;
        return Ok(TEST.get_or_init(|| c));
    }
    bus::system()
}

fn device() -> Result<Proxy<'static>> {
    let conn = conn()?;
    let path: zvariant::OwnedObjectPath = bus::call(conn, DEST, "/net/reactivated/Fprint/Manager", "net.reactivated.Fprint.Manager", "GetDefaultDevice", &())?;
    Proxy::new(conn, DEST, path, DEVICE)
}

/// Whether `user` has any enrolled fingerprints on the default sensor.
pub fn enrolled(user: &str) -> Result<bool> {
    let dev = device()?;
    match dev.call::<_, _, Vec<String>>("ListEnrolledFingers", &(user,)) {
        Ok(f) => Ok(!f.is_empty()),
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == "net.reactivated.Fprint.Error.NoEnrolledPrints" => Ok(false),
        Err(e) => Err(e),
    }
}

/// The fingers `user` has enrolled ("right-index-finger", …).
pub fn fingers(user: &str) -> Result<Vec<String>> {
    match device()?.call::<_, _, Vec<String>>("ListEnrolledFingers", &(user,)) {
        Ok(f) => Ok(f),
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == "net.reactivated.Fprint.Error.NoEnrolledPrints" => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Whether PAM's message `text` is pam_fprintd's, listening: it says so
/// ("Place your finger on the fingerprint reader", "Swipe your right
/// index finger across …") only once it has claimed the sensor, so a
/// second PAM conversation started after it finds the sensor taken, and
/// its pam_fprintd goes straight on to the password. sudo's window and
/// the polkit agent start one so (a security key, or typing, answers it
/// while the finger is listened for).
pub fn listening(text: &str) -> bool {
    text.to_lowercase().contains("finger")
}

/// Whether there's a fingerprint sensor at all.
pub fn available() -> bool {
    device().is_ok()
}

/// fprintd's finger names, in the order a hand is drawn.
pub const FINGERS: [&str; 10] = [
    "left-little-finger",
    "left-ring-finger",
    "left-middle-finger",
    "left-index-finger",
    "left-thumb",
    "right-thumb",
    "right-index-finger",
    "right-middle-finger",
    "right-ring-finger",
    "right-little-finger",
];

/// "right-index-finger" → "Right index finger".
pub fn finger_name(finger: &str) -> String {
    let words = finger.replace('-', " ");
    let mut c = words.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// Forget one enrolled finger of `user`.
pub fn delete(user: &str, finger: &str) -> Result<()> {
    let dev = device()?;
    dev.call_method("Claim", &(user,))?;
    let r = dev.call_method("DeleteEnrolledFinger", &(finger,)).map(|_| ());
    let _ = dev.call_method("Release", &());
    r
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrollEvent {
    /// The reader is listening. A swipe reader needs movement across
    /// the sensor. Other readers expect a touch.
    Ready {
        stages: u32,
        swipe: bool,
    },
    /// The reader accepted another scan.
    Stage,
    /// Ask for another scan and explain why.
    Retry(String),
    Done,
    Failed(String),
}

fn describe_enroll(result: &str) -> &'static str {
    match result {
        "enroll-retry-scan" => "Try again",
        "enroll-swipe-too-short" => "Swipe was too short; try again",
        "enroll-finger-not-centered" => "Center your finger on the sensor",
        "enroll-remove-and-retry" => "Lift your finger and try again",
        "enroll-duplicate" => "That finger is already enrolled",
        "enroll-data-full" => "The sensor has no room for more fingerprints",
        "enroll-disconnected" => "The fingerprint sensor was disconnected",
        _ => "Enrolling didn't work",
    }
}

/// Enroll `finger` for `user`. Blocks until fprintd has enough scans
/// (`Ok(true)`), the user cancels (`Ok(false)`), or enrollment fails.
pub fn enroll(user: &str, finger: &str, stop: &Stop, on: impl FnMut(EnrollEvent)) -> Result<bool> {
    enroll_on(&device()?, user, finger, stop, on)
}

fn enroll_on(dev: &Proxy<'_>, user: &str, finger: &str, stop: &Stop, mut on: impl FnMut(EnrollEvent)) -> Result<bool> {
    if stop.stopped() {
        return Ok(false);
    }
    dev.call_method("Claim", &(user,))?;
    let result = (|| {
        let stages = dev.get_property::<i32>("num-enroll-stages").unwrap_or(0).max(1) as u32;
        let swipe = dev.get_property::<String>("scan-type").is_ok_and(|s| s == "swipe");
        let mut signals = dev.receive_signal("EnrollStatus")?;
        if stop.stopped() {
            return Ok(false);
        }
        dev.call_method("EnrollStart", &(finger,))?;
        // Cancel can reach the reader before enrollment starts. There
        // is then no status to wake this worker until the next touch.
        if stop.stopped() {
            return Ok(false);
        }
        on(EnrollEvent::Ready { stages, swipe });
        loop {
            let Some(msg) = signals.next() else { return Ok(false) };
            if stop.stopped() {
                return Ok(false);
            }
            let (result, done): (String, bool) = msg.body().deserialize()?;
            match result.as_str() {
                "enroll-completed" => {
                    on(EnrollEvent::Done);
                    return Ok(true);
                }
                "enroll-stage-passed" => on(EnrollEvent::Stage),
                r @ ("enroll-retry-scan" | "enroll-swipe-too-short" | "enroll-finger-not-centered" | "enroll-remove-and-retry") => on(EnrollEvent::Retry(describe_enroll(r).into())),
                r => {
                    on(EnrollEvent::Failed(describe_enroll(r).into()));
                    return Ok(false);
                }
            }
            if done {
                return Ok(false);
            }
        }
    })();
    let _ = dev.call_method("EnrollStop", &());
    let _ = dev.call_method("Release", &());
    result
}

/// Stop a running [`enroll`].
pub fn stop_enroll(stop: &Stop) {
    stop.0.store(true, Ordering::SeqCst);
    if let Ok(dev) = device() {
        let _ = dev.call_method("EnrollStop", &());
    }
}

/// Plain words for fprintd's results.
pub fn describe(result: &str) -> &'static str {
    match result {
        "verify-retry-scan" => "Try again",
        "verify-swipe-too-short" => "Swipe was too short; try again",
        "verify-finger-not-centered" => "Center your finger on the sensor",
        "verify-remove-and-retry" => "Lift your finger and try again",
        "verify-no-match" => "Fingerprint not recognized",
        "verify-disconnected" => "The fingerprint sensor was disconnected",
        _ => "The fingerprint sensor isn't working",
    }
}

/// The GUI label for a retry from either enrollment or verification.
/// Keep the original English reason for command-line clients.
pub fn retry_label(reason: &str) -> &'static str {
    match reason {
        "Try again" => "Try again.",
        "Swipe was too short; try again" => "Your swipe was too short. Try again.",
        "Center your finger on the sensor" => "Center your finger on the sensor.",
        "Lift your finger and try again" => "Lift your finger and try again.",
        _ => "The fingerprint sensor couldn’t be used.",
    }
}

/// Whether this service uses pam_fprintd for authentication. A local
/// file takes precedence over the vendor file for each included service.
pub fn pam_uses_reader(service: &str) -> bool {
    pam_fprintd(service, [Path::new("/etc/pam.d"), Path::new("/usr/lib/pam.d")], 0)
}

fn pam_fprintd(service: &str, dirs: [&Path; 2], depth: u8) -> bool {
    let [local, vendor] = dirs;
    let text = match std::fs::read_to_string(local.join(service)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::read_to_string(vendor.join(service)),
        result => result,
    };
    let Ok(text) = text else { return false };
    text.lines().map(|l| l.split('#').next().unwrap_or_default()).any(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        match w.as_slice() {
            [kind, ..] if kind.trim_start_matches('-') == "auth" && l.contains("pam_fprintd") => true,
            [kind, "include" | "substack", s, ..] if kind.trim_start_matches('-') == "auth" && depth < 4 => pam_fprintd(s, dirs, depth + 1),
            ["@include", s] if depth < 4 => pam_fprintd(s, dirs, depth + 1),
            _ => false,
        }
    })
}

/// The sensor, claimed and not listening, until this is dropped: so a
/// PAM stack with pam_fprintd first can't have it and goes
/// straight on to the password.
pub struct Held(Proxy<'static>);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.call_method("Release", &());
    }
}

/// Claim the sensor for `user` (see [`Held`]).
pub fn hold(user: &str) -> Result<Held> {
    let dev = device()?;
    dev.call_method("Claim", &(user,))?;
    Ok(Held(dev))
}

/// Listen for an enrolled finger of `user` until it matches (Ok(true)),
/// `stop` is used (Ok(false)) or the sensor fails.
pub fn verify(user: &str, stop: &Stop, on: impl FnMut(Event)) -> Result<bool> {
    verify_on(&device()?, user, stop, on)
}

fn verify_on(dev: &Proxy<'_>, user: &str, stop: &Stop, mut on: impl FnMut(Event)) -> Result<bool> {
    dev.call_method("Claim", &(user,))?;
    let result = (|| {
        let swipe = dev.get_property::<String>("scan-type").is_ok_and(|s| s == "swipe");
        let mut signals = dev.receive_signal("VerifyStatus")?;
        while !stop.stopped() {
            dev.call_method("VerifyStart", &("any",))?;
            // VerifyStop can arrive before the scan starts. In that case
            // the reader has no canceled scan to report. Release it now.
            if stop.stopped() {
                return Ok(false);
            }
            on(Event::Ready { swipe });
            // One scan: statuses until `done`.
            loop {
                let Some(msg) = signals.next() else { return Ok(false) };
                if stop.stopped() {
                    return Ok(false);
                }
                let (result, done): (String, bool) = msg.body().deserialize()?;
                match result.as_str() {
                    "verify-match" => {
                        on(Event::Match);
                        return Ok(true);
                    }
                    "verify-no-match" => on(Event::NoMatch),
                    r if r.starts_with("verify-") && !matches!(r, "verify-disconnected" | "verify-unknown-error") => on(Event::Retry(describe(r).into())),
                    r => {
                        on(Event::Failed(describe(r).into()));
                        return Ok(false);
                    }
                }
                if done {
                    break;
                }
            }
            let _ = dev.call_method("VerifyStop", &());
        }
        Ok(false)
    })();
    let _ = dev.call_method("VerifyStop", &());
    let _ = dev.call_method("Release", &());
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vendor_polkit_service_follows_the_local_auth_stack() {
        let local = crate::test_dir::new("fingerprint-");
        let vendor = crate::test_dir::new("fingerprint-");
        let uses_reader = || pam_fprintd("polkit-1", [local.path(), vendor.path()], 0);
        std::fs::write(vendor.path().join("polkit-1"), "auth include system-auth\n").unwrap();
        std::fs::write(local.path().join("system-auth"), "auth sufficient pam_fprintd.so\n").unwrap();
        assert!(uses_reader());
        std::fs::write(local.path().join("polkit-1"), "auth required pam_unix.so\n").unwrap();
        assert!(!uses_reader(), "a local service replaced the vendor stack");
    }

    /// Lock waits for the stopped scan to release the reader before
    /// listening again after Remote Desktop disconnects.
    #[test]
    fn a_stop_during_startup_releases_the_reader_for_the_next_scan() {
        next_scan_after(|reader, first| {
            let mut events = Vec::new();
            assert!(!verify_on(reader, "fixture", first, |event| events.push(event)).unwrap());
            assert!(events.is_empty(), "{events:?}");
        });
    }

    #[test]
    fn canceling_while_enrollment_starts_releases_the_reader() {
        next_scan_after(|reader, first| {
            let mut events = Vec::new();
            assert!(!enroll_on(reader, "fixture", "right-index-finger", first, |event| events.push(event)).unwrap());
            assert!(events.is_empty(), "{events:?}");
        });
    }

    fn next_scan_after(cancel: impl FnOnce(&Proxy<'_>, &Stop) + Send + 'static) {
        use std::{os::unix::net::UnixStream, sync::mpsc, time::Duration};
        use zbus::{blocking::connection::Builder, object_server::SignalEmitter};

        struct Reader {
            claimed: AtomicBool,
            first: Stop,
        }

        #[zbus::interface(name = "net.reactivated.Fprint.Device")]
        impl Reader {
            fn claim(&self, _user: &str) -> zbus::fdo::Result<()> {
                if self.claimed.swap(true, Ordering::SeqCst) {
                    return Err(zbus::fdo::Error::Failed("reader still claimed".into()));
                }
                Ok(())
            }

            fn release(&self) {
                self.claimed.store(false, Ordering::SeqCst);
            }

            #[zbus(property, name = "scan-type")]
            fn scan_type(&self) -> &str {
                "press"
            }

            async fn verify_start(&self, _finger: &str, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
                if !self.first.is_stopped() {
                    // Stop arrived before the scan was active. There was
                    // no scan to cancel, so no VerifyStatus will follow.
                    self.first.stop_flag();
                } else {
                    Self::verify_status(&emitter, "verify-match", true).await?;
                }
                Ok(())
            }

            #[zbus(property, name = "num-enroll-stages")]
            fn num_enroll_stages(&self) -> i32 {
                3
            }

            fn enroll_start(&self, _finger: &str) {
                // Cancel arrived before an active enrollment could report it.
                self.first.stop_flag();
            }

            fn enroll_stop(&self) {}

            fn verify_stop(&self) {}

            #[zbus(signal)]
            async fn verify_status(emitter: &SignalEmitter<'_>, result: &str, done: bool) -> zbus::Result<()>;
        }

        let first = Stop::default();
        let reader = Reader { claimed: AtomicBool::new(false), first: first.clone() };
        let (a, b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p().serve_at("/reader", reader).unwrap().build().unwrap());
        let limit = Duration::from_secs(10);
        let client = Builder::async_io_unix_stream(b).p2p().method_timeout(limit).build().unwrap();
        let _server = server.join().unwrap();
        let (done, result) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let reader = Proxy::new(&client, DEST, "/reader", DEVICE).unwrap();
            cancel(&reader, &first);
            let mut events = Vec::new();
            let matched = verify_on(&reader, "fixture", &Stop::default(), |event| events.push(event)).unwrap();
            done.send((matched, events)).unwrap();
        });
        assert_eq!(result.recv_timeout(limit).expect("the next scan did not finish"), (true, vec![Event::Ready { swipe: false }, Event::Match]));
        worker.join().unwrap();
    }

    /// Stop as soon as the sensor is listening and claim it again.
    /// Needs permission to verify (root, or an active session).
    #[test]
    #[ignore]
    fn live_start_and_stop() {
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let user = std::env::var("FPRINT_USER").unwrap_or_else(|_| crate::auth::current_user().unwrap());
        assert!(enrolled(&user).unwrap(), "{user} has no fingerprints");
        let stop = Stop::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready, listening) = std::sync::mpsc::channel();
        let s = stop.clone();
        std::thread::spawn(move || {
            let r = verify(&user, &s, |event| {
                let _ = ready.send(event);
            });
            let _ = tx.send(r.map_err(|e| e.to_string()));
        });
        let first = listening.recv_timeout(HANG_GUARD).expect("the sensor never started listening");
        stop.stop();
        let r = rx.recv_timeout(HANG_GUARD).expect("verify never returned after stop");
        assert_eq!(first, Event::Ready { swipe: false });
        assert_eq!(r, Ok(false));
        // Released: another claim works.
        let dev = device().unwrap();
        dev.call_method("Claim", &(crate::auth::current_user().unwrap(),)).unwrap();
        dev.call_method("Release", &()).unwrap();
    }

    #[test]
    fn finger_names() {
        assert_eq!(finger_name("right-index-finger"), "Right index finger");
        assert_eq!(finger_name("left-thumb"), "Left thumb");
        assert_eq!(FINGERS.len(), 10);
    }

    #[test]
    fn words() {
        assert_eq!(describe("verify-retry-scan"), "Try again");
        assert_eq!(describe("verify-no-match"), "Fingerprint not recognized");
        assert_eq!(describe("something-new"), "The fingerprint sensor isn't working");
    }
}

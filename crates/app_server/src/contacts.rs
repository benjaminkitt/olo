//! A touchpad's contacts as the pad reports them (each one's place, size
//! and pressure), for whoever asks (`EventKind::TouchContacts`:
//! Preferences' palm trainer, which shows them live and learns from
//! them). Every touchpad libinput opens, not only those the touch filter
//! filters: a pad that reports no contact size (a ThinkPad's Goodix)
//! gives none (its pressure is its click's force: a palm laid flat
//! weighs 0), and what its firmware says each contact is (a palm, it may
//! say); and whether the pad's button is down (its click).
//!
//! libinput doesn't give them out (only pointer motion and gestures), and
//! a resting palm, which the touch filter hides, gives nothing at all.
//! So libinput's way to the devices ([`Interface`], through the session
//! as Smithay's own) keeps a copy of each filtered pad's descriptor
//! (`touch_filter::DEVICES`) for app_server's loop. The loop wakes on that
//! copy when the pad reports, as it does for libinput anyway (no wakeup
//! of its own). Only while someone asks, it reads every slot's state
//! with `EVIOCGMTSLOTS`, the kernel's latest, which leaves the events to
//! libinput, and says it on when it changed.

#[cfg(feature = "udev")]
use std::{collections::HashMap, os::fd::RawFd, path::Path};
use std::{
    os::fd::{AsRawFd, OwnedFd},
    path::PathBuf,
};

use olo_protocol::touchpad::{PadAxes, TouchContact};
#[cfg(feature = "udev")]
use smithay::backend::session::{AsErrno, Session, libseat::LibSeatSession};

/// A pad opened (its path and a copy of libinput's descriptor), or closed.
pub enum Pad {
    Opened(PathBuf, OwnedFd),
    Closed(PathBuf),
}

/// libinput's way to the devices: the session's, telling app_server's
/// loop of each filtered pad.
#[cfg(feature = "udev")]
pub struct Interface {
    opener: Opener,
    pads: smithay::reexports::calloop::channel::Sender<Pad>,
    /// libinput's descriptors of the pads, by number, to know which one
    /// closes.
    open: HashMap<RawFd, PathBuf>,
}

/// Who opens a device: the session itself (libinput on app_server's
/// loop), or the loop asked (libinput on the input thread: the session
/// is the loop's alone).
#[cfg(feature = "udev")]
enum Opener {
    Session(LibSeatSession),
    Asking(smithay::reexports::calloop::channel::Sender<Request>),
}

/// The input thread's asks of the loop: a device opened (the answer to
/// wait for) or closed; and that it has stopped, after closing every
/// device (so the loop opens them only once the thread has let go:
/// logind gives a session each device once).
#[cfg(feature = "udev")]
pub enum Request {
    Open(PathBuf, i32, std::sync::mpsc::SyncSender<Result<OwnedFd, i32>>),
    Close(OwnedFd),
    Stopped,
}

#[cfg(feature = "udev")]
impl Request {
    /// The loop's side: done with the session.
    pub fn answer(self, session: &mut LibSeatSession) {
        use rustix::fs::OFlags;
        match self {
            Request::Open(path, flags, answer) => {
                let _ = answer.send(session.open(&path, OFlags::from_bits_truncate(flags as u32)).map_err(|e| e.as_errno().unwrap_or(1)));
            }
            Request::Close(fd) => {
                let _ = session.close(fd);
            }
            Request::Stopped => {}
        }
    }
}

#[cfg(feature = "udev")]
impl Interface {
    pub fn new(session: LibSeatSession, pads: smithay::reexports::calloop::channel::Sender<Pad>) -> Interface {
        Interface { opener: Opener::Session(session), pads, open: HashMap::new() }
    }

    /// For the input thread: each device opened by asking the loop.
    pub fn asking(requests: smithay::reexports::calloop::channel::Sender<Request>, pads: smithay::reexports::calloop::channel::Sender<Pad>) -> Interface {
        Interface { opener: Opener::Asking(requests), pads, open: HashMap::new() }
    }
}

#[cfg(feature = "udev")]
impl smithay::reexports::input::LibinputInterface for Interface {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        use rustix::fs::OFlags;
        let fd = match &mut self.opener {
            Opener::Session(session) => session.open(path, OFlags::from_bits_truncate(flags as u32)).map_err(|e| e.as_errno().unwrap_or(1))?,
            Opener::Asking(requests) => {
                let (answer, answered) = std::sync::mpsc::sync_channel(1);
                requests.send(Request::Open(path.to_owned(), flags, answer)).map_err(|_| libc::ENODEV)?;
                answered.recv().map_err(|_| libc::ENODEV)??
            }
        };
        if (name(&fd).is_some_and(|n| crate::touch_filter::DEVICES.iter().any(|d| n.contains(d))) || is_touchpad(&fd))
            && let Ok(copy) = fd.try_clone()
        {
            self.open.insert(fd.as_raw_fd(), path.to_owned());
            let _ = self.pads.send(Pad::Opened(path.to_owned(), copy));
        }
        Ok(fd)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        if let Some(path) = self.open.remove(&fd.as_raw_fd()) {
            let _ = self.pads.send(Pad::Closed(path));
        }
        match &mut self.opener {
            Opener::Session(session) => {
                let _ = session.close(fd);
            }
            Opener::Asking(requests) => {
                let _ = requests.send(Request::Close(fd));
            }
        }
    }
}

const ABS_MT_SLOT: u32 = 0x2f;
const ABS_MT_TOUCH_MAJOR: u32 = 0x30;
const ABS_MT_TOUCH_MINOR: u32 = 0x31;
const ABS_MT_WIDTH_MAJOR: u32 = 0x32;
const ABS_MT_ORIENTATION: u32 = 0x34;
const ABS_MT_POSITION_X: u32 = 0x35;
const ABS_MT_POSITION_Y: u32 = 0x36;
const ABS_MT_TOOL_TYPE: u32 = 0x37;
const ABS_MT_TRACKING_ID: u32 = 0x39;
const ABS_MT_PRESSURE: u32 = 0x3a;

/// `_IOC(_IOC_READ, 'E', nr, size)`.
const fn eviocg(nr: u32, size: usize) -> libc::c_ulong {
    ((2 << 30) | ((size as u32) << 16) | ((b'E' as u32) << 8) | nr) as libc::c_ulong
}

/// The device's name (`EVIOCGNAME`).
fn name(fd: &OwnedFd) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the kernel writes at most `buf.len()` bytes.
    let n = unsafe { libc::ioctl(fd.as_raw_fd(), eviocg(0x06, buf.len()), buf.as_mut_ptr()) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..(n as usize).saturating_sub(1)]).into_owned())
}

/// Whether the device is a touchpad: a pointer, not on a screen
/// (`INPUT_PROP_POINTER`, not `INPUT_PROP_DIRECT`: `EVIOCGPROP`), with
/// contacts' places.
fn is_touchpad(fd: &OwnedFd) -> bool {
    let mut props = [0u8; 8];
    // SAFETY: the kernel writes at most `props.len()` bytes.
    let n = unsafe { libc::ioctl(fd.as_raw_fd(), eviocg(0x09, props.len()), props.as_mut_ptr()) };
    let (pointer, direct) = (props[0] & 1 != 0, props[0] & 2 != 0);
    n > 0 && pointer && !direct && abs(fd, ABS_MT_POSITION_X).is_some()
}

/// Whether the pad's button is down (`EVIOCGKEY`, BTN_LEFT).
fn button(fd: &OwnedFd) -> bool {
    const BTN_LEFT: usize = 0x110;
    let mut keys = [0u8; 96];
    // SAFETY: the kernel writes at most `keys.len()` bytes.
    let n = unsafe { libc::ioctl(fd.as_raw_fd(), eviocg(0x18, keys.len()), keys.as_mut_ptr()) };
    n > 0 && keys[BTN_LEFT / 8] & (1 << (BTN_LEFT % 8)) != 0
}

/// An axis's minimum, maximum and resolution (`EVIOCGABS`).
fn abs(fd: &OwnedFd, code: u32) -> Option<(i32, i32, i32)> {
    let mut info = [0i32; 6];
    // SAFETY: `input_absinfo` is six i32s.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), eviocg(0x40 + code, std::mem::size_of_val(&info)), info.as_mut_ptr()) };
    (r >= 0).then_some((info[1], info[2], info[5]))
}

/// A pad being watched: its axes, how many slots it has, and what was
/// last said.
pub struct Watch {
    pub axes: PadAxes,
    slots: usize,
    last: Option<(Vec<TouchContact>, bool)>,
}

impl Watch {
    pub fn new(fd: &OwnedFd) -> Option<Watch> {
        let (x_min, x_max, x_res) = abs(fd, ABS_MT_POSITION_X)?;
        let (y_min, y_max, y_res) = abs(fd, ABS_MT_POSITION_Y)?;
        let (_, pressure_max, _) = abs(fd, ABS_MT_PRESSURE).unwrap_or((0, 0, 0));
        // (No size: none is said; `size_from_pressure` says so.)
        let (size_max, size_from_pressure) = match abs(fd, ABS_MT_TOUCH_MAJOR) {
            Some((_, max, _)) => (max, false),
            None => (0, true),
        };
        let (_, slot_max, _) = abs(fd, ABS_MT_SLOT)?;
        let orientation_max = abs(fd, ABS_MT_ORIENTATION).map_or(0, |(_, max, _)| max);
        let axes = PadAxes { name: name(fd).unwrap_or_default(), x_min, x_max, y_min, y_max, x_res, y_res, size_max, pressure_max, orientation_max, size_from_pressure };
        Some(Watch { axes, slots: (slot_max + 1).clamp(1, 32) as usize, last: None })
    }

    /// What's on the pad now, and whether its button is down, if either
    /// changed since last said.
    pub fn changed(&mut self, fd: &OwnedFd) -> Option<(Vec<TouchContact>, bool)> {
        let now = (self.read(fd)?, button(fd));
        if self.last.as_ref() == Some(&now) {
            return None;
        }
        self.last = Some(now.clone());
        Some(now)
    }

    /// Every slot's values for `code` (`EVIOCGMTSLOTS`).
    fn slots(&self, fd: &OwnedFd, code: u32) -> Option<Vec<i32>> {
        let mut buf = vec![0i32; 1 + self.slots];
        buf[0] = code as i32;
        // SAFETY: the kernel reads the code and writes at most `slots`
        // values after it, within the buffer's size given.
        let r = unsafe { libc::ioctl(fd.as_raw_fd(), eviocg(0x0a, buf.len() * 4), buf.as_mut_ptr()) };
        (r >= 0).then(|| buf.split_off(1))
    }

    fn read(&self, fd: &OwnedFd) -> Option<Vec<TouchContact>> {
        let ids = self.slots(fd, ABS_MT_TRACKING_ID)?;
        if ids.iter().all(|id| *id < 0) {
            return Some(Vec::new());
        }
        let [x, y, major, minor, pressure, orientation, width, tool] =
            [ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_TOUCH_MAJOR, ABS_MT_TOUCH_MINOR, ABS_MT_PRESSURE, ABS_MT_ORIENTATION, ABS_MT_WIDTH_MAJOR, ABS_MT_TOOL_TYPE]
                .map(|c| self.slots(fd, c).unwrap_or_else(|| vec![0; self.slots]));
        let sized = !self.axes.size_from_pressure;
        Some(
            (0..self.slots)
                .filter(|&i| ids[i] >= 0)
                .map(|i| TouchContact {
                    id: ids[i],
                    x: x[i],
                    y: y[i],
                    major: if sized { major[i] } else { 0 },
                    minor: if sized { minor[i] } else { 0 },
                    pressure: pressure[i],
                    orientation: orientation[i],
                    width: width[i],
                    tool: tool[i],
                })
                .collect(),
        )
    }
}

/// When a key was last pressed (`now_us`), for the palm model's "while
/// typing" (0: never).
static LAST_KEY_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn note_key() {
    LAST_KEY_US.store(now_us(), std::sync::atomic::Ordering::Relaxed);
}

/// Microseconds since a key was last pressed (u64::MAX: never).
pub fn since_key_us() -> u64 {
    match LAST_KEY_US.load(std::sync::atomic::Ordering::Relaxed) {
        0 => u64::MAX,
        at => now_us().saturating_sub(at),
    }
}

/// Microseconds on the monotonic clock (as evdev's and libinput's).
pub fn now_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain clock_gettime into a timespec of ours.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

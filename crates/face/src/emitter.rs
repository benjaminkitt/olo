//! The infrared emitter: the flood light the camera's infrared frames
//! need. Some cameras light it whenever their infrared node streams;
//! others (Chicony's, in ThinkPads among them) wait to be told through a
//! vendor control in one of their UVC extension units, which Windows
//! Hello's driver knows and Linux doesn't. Olo finds it as Windows' own
//! setup would: for each control of the infrared interface's extension
//! units that can be set, each value its range suggests, set while the
//! frames are watched for the flood (the face's region, or the whole
//! frame, a good deal brighter); the one that lights it is kept (per
//! camera, by its USB id) and set each time the camera opens. Whatever
//! didn't is put back as it was.

use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{camera::Frames, model::Gray};

const UVCIOC_CTRL_QUERY: libc::c_ulong = ((3u64 << 30) | (16u64 << 16) | ((b'u' as u64) << 8) | 0x21) as libc::c_ulong;
const SET_CUR: u8 = 0x01;
const GET_CUR: u8 = 0x81;
const GET_MAX: u8 = 0x83;
const GET_LEN: u8 = 0x85;
const GET_INFO: u8 = 0x86;
const GET_DEF: u8 = 0x87;

/// How a camera's emitter is lit: its extension unit, the control, the
/// value to set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emitter {
    /// The camera's USB vendor and product ("04f2:b8b3").
    pub camera: String,
    pub unit: u8,
    pub selector: u8,
    pub value: Vec<u8>,
}

fn query(fd: &OwnedFd, unit: u8, selector: u8, q: u8, data: &mut [u8]) -> io::Result<()> {
    #[repr(C)]
    struct Query {
        unit: u8,
        selector: u8,
        query: u8,
        size: u16,
        data: *mut u8,
    }
    let mut x = Query { unit, selector, query: q, size: data.len() as u16, data: data.as_mut_ptr() };
    // SAFETY: the struct the request names, its data `size` long.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), UVCIOC_CTRL_QUERY, &mut x as *mut Query) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

type Control<'a> = dyn Fn(u8, u8, u8, &mut [u8]) -> io::Result<()> + 'a;

/// A control's length (bytes), if it has one.
fn len(control: &Control<'_>, unit: u8, selector: u8) -> Option<usize> {
    let mut b = [0u8; 2];
    control(unit, selector, GET_LEN, &mut b).ok()?;
    Some(u16::from_le_bytes(b) as usize).filter(|n| (1..=64).contains(n))
}

fn get(control: &Control<'_>, unit: u8, selector: u8, q: u8, n: usize) -> Option<Vec<u8>> {
    let mut b = vec![0u8; n];
    control(unit, selector, q, &mut b).ok().map(|_| b)
}

/// Set a control (`value` its whole length).
pub fn set(fd: &OwnedFd, unit: u8, selector: u8, value: &[u8]) -> io::Result<()> {
    let mut b = value.to_vec();
    query(fd, unit, selector, SET_CUR, &mut b)
}

/// The extension units of a camera's interface (its sysfs directory,
/// "…/3-4:1.2"): each unit's id and the selectors its bitmap says it has.
pub fn units(interface: &Path) -> Vec<(u8, Vec<u8>)> {
    let Some(dev) = interface.parent() else { return Vec::new() };
    let Ok(b) = std::fs::read(dev.join("descriptors")) else { return Vec::new() };
    let number: u8 = std::fs::read_to_string(interface.join("bInterfaceNumber")).ok().and_then(|s| u8::from_str_radix(s.trim(), 16).ok()).unwrap_or(0);
    let (mut out, mut i, mut iface) = (Vec::new(), 0usize, None::<(u8, u8, u8)>);
    while i + 2 <= b.len() {
        let len = b[i] as usize;
        if len < 2 || i + len > b.len() {
            break;
        }
        let kind = b[i + 1];
        if kind == 4 && len >= 7 {
            iface = Some((b[i + 2], b[i + 5], b[i + 6]));
        }
        // A video control interface's extension unit.
        if kind == 0x24 && len >= 24 && b[i + 2] == 6 && iface.is_some_and(|f| f.0 == number && f.1 == 0x0e && f.2 == 1) {
            let unit = b[i + 3];
            let pins = b[i + 21] as usize;
            let size = b.get(i + 22 + pins).copied().unwrap_or(0) as usize;
            let bitmap = b.get(i + 23 + pins..i + 23 + pins + size).unwrap_or(&[]);
            let selectors = (0..bitmap.len() * 8).filter(|k| bitmap[k / 8] & (1 << (k % 8)) != 0).map(|k| (k + 1) as u8).collect();
            out.push((unit, selectors));
        }
        i += len;
    }
    out
}

/// The brightness of frames lit by the flood before anything is set: an
/// unlit infrared camera indoors sees little (the ThinkPad's tens).
const LIT_ALREADY: f32 = 120.0;

/// A frame's brightness: the mean of its middle half (where a face is).
fn brightness(g: &Gray) -> f32 {
    g.mean_in([g.w as f32 / 4.0, g.h as f32 / 4.0, g.w as f32 / 2.0, g.h as f32 / 2.0])
}

/// The brightest of the next few frames (an emitter that flashes every
/// other frame lights one of them).
fn lit(frames: &mut dyn Frames, n: usize) -> Option<f32> {
    (0..n).filter_map(|_| frames.frame(Duration::from_millis(500)).ok()).map(|f| brightness(&f)).reduce(f32::max)
}

/// Values to try for a control `n` long whose current value is `cur`
/// and range tops at `max`: its maximum, and the current with each byte
/// in turn raised to 1, 2 and 3 (as vendor controls take a mode and an
/// intensity).
fn candidates(cur: &[u8], max: Option<&[u8]>, def: Option<&[u8]>) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut add = |v: Vec<u8>| {
        if v != cur && !out.contains(&v) {
            out.push(v);
        }
    };
    if let Some(m) = max {
        add(m.to_vec());
    }
    if let Some(d) = def {
        add(d.to_vec());
    }
    for i in 0..cur.len().min(9) {
        for v in 1..=3u8 {
            let mut c = cur.to_vec();
            c[i] = v;
            add(c);
        }
    }
    out
}

/// Find the control that lights the emitter of the camera streaming in
/// `frames` (its node `fd`, its interface `interface`): `None` if it's
/// lit already or nothing tried lit it. Each control tried is put back.
/// `say` hears what's being tried.
pub fn find(fd: &OwnedFd, frames: &mut dyn Frames, interface: &Path, camera: &str, say: &dyn Fn(&str)) -> Option<Emitter> {
    probe(frames, camera, say, || units(interface), &|unit, selector, request, data| query(fd, unit, selector, request, data))
}

fn probe(
    frames: &mut dyn Frames,
    camera: &str,
    say: &dyn Fn(&str),
    units: impl FnOnce() -> Vec<(u8, Vec<u8>)>,
    control: &Control<'_>,
) -> Option<Emitter> {
    // Let exposure settle. Without a reading we cannot tell whether
    // the camera already lights its own flood.
    for _ in 0..8 {
        let _ = frames.frame(Duration::from_millis(500));
    }
    let base = lit(frames, 4)?;
    // Lit already: a camera that lights its own flood while it streams
    // (HP's Luxvisions, 30c9:0040, at 254 of 255) needs no control, and
    // writing its vendor controls one after another is what took that
    // one off the bus (2026-12-11).
    if base >= LIT_ALREADY {
        say(&format!("lit already at {base:.0}"));
        return None;
    }
    say(&format!("dark at {base:.0}"));
    for (unit, selectors) in units() {
        for selector in selectors {
            let Some(n) = len(control, unit, selector) else { continue };
            // Only what can be both read and set.
            let info = get(control, unit, selector, GET_INFO, 1).map(|b| b[0]).unwrap_or(0);
            if info & 0x03 != 0x03 {
                continue;
            }
            let Some(mut cur) = get(control, unit, selector, GET_CUR, n) else { continue };
            let (max, def) = (get(control, unit, selector, GET_MAX, n), get(control, unit, selector, GET_DEF, n));
            for mut value in candidates(&cur, max.as_deref(), def.as_deref()) {
                if control(unit, selector, SET_CUR, &mut value).is_err() {
                    continue;
                }
                // A black frame is a reading. If the stream stops, try to
                // restore the previous value and leave the camera alone.
                let Some(now) = lit(frames, 6) else {
                    let _ = control(unit, selector, SET_CUR, &mut cur);
                    return None;
                };
                say(&format!("unit {unit} control {selector} {value:02x?}: {now:.0}"));
                // The flood: well over the dark frames.
                if now > base + 25.0 && now > base * 1.5 {
                    return Some(Emitter { camera: camera.to_owned(), unit, selector, value });
                }
            }
            let _ = control(unit, selector, SET_CUR, &mut cur);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Camera {
        light: Option<u8>,
        control: std::cell::Cell<u8>,
        writes: std::cell::RefCell<Vec<u8>>,
        unplug: bool,
    }

    impl Frames for &Camera {
        fn frame(&mut self, _: Duration) -> io::Result<Gray> {
            if self.unplug && self.control.get() != 0 {
                return Err(io::ErrorKind::NotConnected.into());
            }
            let base = self.light.ok_or(io::ErrorKind::NotConnected)?;
            let level = if self.control.get() == 2 { 220 } else { base };
            Ok(Gray { w: 4, h: 4, data: vec![level; 16] })
        }
    }

    fn camera(light: Option<u8>, unplug: bool) -> (Option<Emitter>, Vec<u8>) {
        let camera = Camera { light, control: 0.into(), writes: Default::default(), unplug };
        let found = probe(&mut &camera, "test", &|_| {}, || vec![(1, vec![1])], &|_, _, request, data| {
            match request {
                GET_LEN => data.copy_from_slice(&1u16.to_le_bytes()),
                GET_INFO => data[0] = 3,
                GET_CUR => data[0] = camera.control.get(),
                SET_CUR => {
                    camera.writes.borrow_mut().push(data[0]);
                    camera.control.set(data[0]);
                }
                _ => return Err(io::ErrorKind::Unsupported.into()),
            }
            Ok(())
        });
        (found, camera.writes.into_inner())
    }

    #[test]
    fn no_emitter_writes_without_frames_or_with_a_self_lit_camera() {
        assert_eq!(camera(None, false), (None, vec![]));
        assert_eq!(camera(Some(254), false), (None, vec![]));
    }

    #[test]
    fn black_frames_allow_another_try_but_a_lost_stream_restores_the_control() {
        assert_eq!(camera(Some(0), false).0.unwrap().value, [2]);
        assert_eq!(camera(Some(20), true), (None, vec![1, 0]));
    }

    #[test]
    fn values_to_try() {
        let c = candidates(&[0, 0, 0], Some(&[3, 3, 3]), None);
        assert_eq!(c[0], vec![3, 3, 3]);
        assert!(c.contains(&vec![1, 0, 0]) && c.contains(&vec![0, 0, 2]));
        assert!(!c.contains(&vec![0, 0, 0]));
    }

    /// The ThinkPad's camera's units, from its descriptors (read-only):
    /// `cargo test -p olo-face units -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn this_machines_units() {
        for dev in crate::camera::infrared() {
            let iface = crate::camera::usb_interface(&dev).unwrap();
            println!("{} {}: {:?}", dev.display(), iface.display(), units(&iface));
        }
    }
}

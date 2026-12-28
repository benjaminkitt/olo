//! The same scroll goes the same distance in every program.
//!
//! Olo's apps scroll a touchpad's axis values as logical pixels and a
//! wheel notch 48 of them. Chromium (Chrome, Chromium and Electron apps)
//! scrolls a touchpad's values twelve times as far and a notch 120
//! pixels; GTK 4 a touchpad's values two and a half times as far (a notch
//! the same 48); GTK 3 a tenth of either value times its scrolled area's
//! height to the power ⅔ (`get_scroll_unit`), which app_server knows only
//! as the window's. Their scrolls are scaled here so they match (measured
//! with a ruler page and numbered lines; see HACKING.md, "Scrolling").

use olo_sync::Mutex;
use std::{collections::HashMap, path::Path, time::Duration};

use smithay::{backend::input::AxisSource, input::pointer::AxisFrame};

/// Chromium starts a fling of its own when a finger scroll stops within
/// 200 ms of its last move (`kFlingStartTimeoutMs`); this, with room for
/// it to read them late.
pub const CHROMIUM_FLINGS_WITHIN: Duration = Duration::from_millis(250);

/// Carry the fraction of a Wayland wheel unit that did not fit in
/// the last report. The two axes can turn independently.
#[derive(Debug, Default)]
pub(crate) struct WheelAxis {
    speed: f64,
    remainder: f64,
    held: f64,
    fifths: i32,
    held_chromium: f64,
}

impl WheelAxis {
    fn chromium(&mut self, value: f64, units: i32) -> (f64, i32) {
        // Chromium uses two fifths of the wheel units. Round the
        // running distance so two halves travel as far as a full turn.
        let value = value * (48. / 120.);
        if units == 0 {
            return (value, 0);
        }
        let fifths = i64::from(units) * 2 + i64::from(self.fifths);
        let sent = (fifths + 2 * fifths.signum()) / 5;
        self.fifths = (fifths - 5 * sent) as i32;
        if sent == 0 {
            self.held_chromium += value;
            return (0., 0);
        }
        (value + std::mem::take(&mut self.held_chromium), sent as i32)
    }

    pub(crate) fn scale(&mut self, value: f64, steps: Option<f64>, speed: f64) -> (f64, Option<f64>) {
        let value = value * speed;
        let Some(steps) = steps.filter(|&d| d != 0.) else { return (value, steps) };
        // Start a new turn after reversing direction or changing speed.
        let units = (speed * 120.).round().copysign(steps);
        if self.speed != units {
            *self = Self { speed: units, ..Default::default() };
        }
        // Multiply first so all 120 units of a notch add up exactly,
        // even when the device splits it into uneven reports.
        let scaled = steps * units.abs() + self.remainder;
        let whole = (scaled / 120.).trunc();
        self.remainder = scaled - whole * 120.;
        // Wayland omits a zero value120. Send its companion axis
        // distance with the next unit so it cannot scroll twice.
        if whole == 0. {
            self.held += value;
            return (0., Some(0.));
        }
        (value + std::mem::take(&mut self.held), Some(whole))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Toolkit {
    /// Scrolls the values as given (the default).
    AsGiven,
    /// Olo's kit: as given, and it takes a glide as one (`pace.rs`).
    Olo,
    Chromium,
    Gtk4,
    Gtk3,
}

/// `toolkit` as `Reply::Frames`' `wheel` names it.
pub fn name(toolkit: Toolkit) -> &'static str {
    match toolkit {
        Toolkit::AsGiven => "as given",
        Toolkit::Olo => "olo",
        Toolkit::Chromium => "chromium",
        Toolkit::Gtk4 => "gtk4",
        Toolkit::Gtk3 => "gtk3",
    }
}

/// What draws `pid`'s windows, as far as scrolling goes (remembered per
/// process; a pid is reused only after its process is gone).
pub fn toolkit(pid: i32) -> Toolkit {
    static SEEN: Mutex<Option<HashMap<i32, Toolkit>>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashMap::new);
    if seen.len() > 512 {
        seen.clear();
    }
    *seen.entry(pid).or_insert_with(|| {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        match exe.as_deref().and_then(Path::parent) {
            // Before the socket: olo-chrome answers on one named after
            // Chrome's pid too (its page trees).
            Some(dir) if is_chromium(dir) => Toolkit::Chromium,
            // Every kit app answers on a socket named after its pid
            // (olo_kit::commands).
            _ if runtime_dir().join(format!("olo-menus-{pid}.sock")).exists() => Toolkit::Olo,
            _ if maps(pid, "/libgtk-4.so") => Toolkit::Gtk4,
            _ if maps(pid, "/libgtk-3.so") => Toolkit::Gtk3,
            _ => Toolkit::AsGiven,
        }
    })
}

/// The runtime folder: `XDG_RUNTIME_DIR`, unless it is unset, empty or
/// relative (which the XDG base directory rules say to ignore), and
/// then the standard one.
fn runtime_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).filter(|d| d.is_absolute()).unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::getuid() }).into())
}

/// Chromium's builds keep these beside the program (Chrome, Chromium,
/// Electron apps alike).
fn is_chromium(dir: &Path) -> bool {
    dir.join("icudtl.dat").exists() && (dir.join("v8_context_snapshot.bin").exists() || dir.join("snapshot_blob.bin").exists())
}

/// Whether `pid` has a library whose path contains `lib` loaded.
fn maps(pid: i32, lib: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/maps")).is_ok_and(|m| m.contains(lib))
}

/// `frame` as `toolkit` should get it, in a window `height` logical
/// pixels high (what GTK 3 goes by).
pub fn adjust(frame: AxisFrame, toolkit: Toolkit, height: Option<i32>) -> AxisFrame {
    adjust_for_surface(frame, toolkit, height, &mut Default::default())
}

pub(crate) fn adjust_for_surface(mut frame: AxisFrame, toolkit: Toolkit, height: Option<i32>, axes: &mut [WheelAxis; 2]) -> AxisFrame {
    let wheel = matches!(frame.source, Some(AxisSource::Wheel | AxisSource::WheelTilt));
    let scale = match (toolkit, wheel) {
        (Toolkit::AsGiven | Toolkit::Olo, _) => return frame,
        (Toolkit::Chromium, true) => {
            let (h, v) = frame.v120.unwrap_or_default();
            let (x, h) = axes[0].chromium(frame.axis.0, h);
            let (y, v) = axes[1].chromium(frame.axis.1, v);
            frame.axis = (x, y);
            frame.v120 = frame.v120.map(|_| (h, v));
            return frame;
        }
        (Toolkit::Chromium, false) => 1.0 / 12.0,
        (Toolkit::Gtk4, true) => return frame,
        (Toolkit::Gtk4, false) => 1.0 / 2.5,
        (Toolkit::Gtk3, _) => {
            // It goes value / 10 × page^⅔: a finger's values as they are,
            // a notch (15° of value) 48. Its value, not its notches, is
            // what it reads.
            let unit = (height.unwrap_or(600).max(50) as f64).powf(2.0 / 3.0) / 10.0;
            let scale = if wheel { 48.0 / 15.0 / unit } else { 1.0 / unit };
            frame.axis = (frame.axis.0 * scale, frame.axis.1 * scale);
            return frame;
        }
    };
    frame.axis = (frame.axis.0 * scale, frame.axis.1 * scale);
    frame.v120 = frame.v120.map(|(h, v)| ((h as f64 * scale).round() as i32, (v as f64 * scale).round() as i32));
    frame
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::input::{Axis, InputTime};

    #[test]
    fn high_resolution_reports_add_up_to_the_same_notch_at_every_speed() {
        for (speed, count) in [(0.55, 8), (0.25, 12), (0.25, 120)] {
            let mut axis = WheelAxis::default();
            let mut step_sum = 0.;
            let mut value_sum = 0.;
            for _ in 0..count {
                let (value, steps) = axis.scale(15. / count as f64, Some(120. / count as f64), speed);
                assert_eq!(value == 0., steps == Some(0.));
                step_sum += steps.unwrap();
                value_sum += value;
            }
            assert_eq!(step_sum, (speed * 120.).round(), "{count} reports at {speed}");
            assert!((value_sum - 15. * speed).abs() < 1e-6);
        }
    }

    #[test]
    fn uneven_reports_keep_their_axis_and_direction() {
        let mut axis = WheelAxis::default();
        for twentieths in 5..=80 {
            let speed = twentieths as f32 * 0.05;
            for direction in [-1., 1.] {
                let steps = [1., 5., 13., 100., 1.];
                for _ in 0..8 {
                    let sent: f64 = steps.into_iter().map(|d| axis.scale(direction * d / 8., Some(direction * d), speed as f64).1.unwrap()).sum();
                    assert_eq!(sent, direction * 6. * twentieths as f64);
                }
            }
        }
        assert_eq!(axis.scale(1., Some(1.), 0.25), (0., Some(0.)));
        assert_eq!(axis.scale(-1., Some(-4.), 0.25), (-0.25, Some(-1.)));
        assert_eq!(axis.scale(1., Some(2.), 0.25), (0., Some(0.)));
        assert_eq!(axis.scale(15., Some(120.), 1.5), (22.5, Some(180.)));
        assert_eq!(axis.scale(4., None, 0.5), (2., None));
    }

    #[test]
    fn chromium_wheel_distance_is_independent_of_report_boundaries() {
        let deliver = |axis: &mut WheelAxis, speed: f64, reports: &[i32]| {
            let mut value = 0.;
            let mut units = 0;
            for &report in reports {
                let (v, u) = axis.scale(report as f64 / 8., Some(report as f64), speed);
                let (v, u) = axis.chromium(v, u.unwrap() as i32);
                assert_eq!(v == 0., u == 0);
                value += v;
                units += u;
            }
            (value, units)
        };
        for sign in [-1, 1] {
            let (mut split, mut single) = (WheelAxis::default(), WheelAxis::default());
            for expected in [26, 27, 26, 27, 26] {
                let (value, part) = deliver(&mut split, 0.55, &[45 * sign, 15 * sign, 60 * sign]);
                let (angle, full) = deliver(&mut single, 0.55, &[120 * sign]);
                assert_eq!(part, full);
                assert_eq!(part, sign * expected);
                assert!((value - angle).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn a_tiny_wheel_report_waits_for_its_own_direction() {
        let mut axis = WheelAxis::default();
        let mut send = |d: i32| {
            let (value, units) = axis.scale(d as f64 / 8., Some(d as f64), 0.25);
            axis.chromium(value, units.unwrap() as i32)
        };
        assert_eq!(send(4), (0., 0));
        assert_eq!(send(0), (0., 0));
        assert_eq!(send(4), (0.1, 1));
        assert_eq!(send(4), (0., 0));
        assert_eq!(send(-1), (0., 0));
        assert_eq!(send(8), (0.1, 1));
    }

    #[test]
    fn chromium_keeps_a_fraction_on_each_axis_until_the_next_report() {
        let mut axes = [WheelAxis::default(), WheelAxis::default()];
        let mut send = |axis: Axis, amount: f64| {
            let index = usize::from(axis == Axis::Vertical);
            let (value, steps) = axes[index].scale(amount / 8., Some(amount), 0.25);
            let frame = AxisFrame::new(InputTime::now()).source(AxisSource::Wheel).value(axis, value).v120(axis, steps.unwrap() as i32);
            let sent = adjust_for_surface(frame, Toolkit::Chromium, None, &mut axes);
            (sent.axis, sent.v120.unwrap())
        };
        assert_eq!(send(Axis::Vertical, 4.), ((0., 0.), (0, 0)));
        assert_eq!(send(Axis::Horizontal, -4.), ((0., 0.), (0, 0)));
        assert_eq!(send(Axis::Vertical, 4.), ((0., 0.1), (0, 1)));
        assert_eq!(send(Axis::Horizontal, -4.), ((-0.1, 0.), (-1, 0)));
    }

    #[test]
    fn chromium_matches_olo() {
        let finger = AxisFrame::new(InputTime::now()).source(AxisSource::Finger).value(Axis::Vertical, 24.0);
        assert_eq!(adjust(finger, Toolkit::Chromium, None).axis.1, 2.0);
        assert_eq!(adjust(finger, Toolkit::AsGiven, None).axis.1, 24.0);
        let wheel = AxisFrame::new(InputTime::now()).source(AxisSource::Wheel).value(Axis::Vertical, 15.0).v120(Axis::Vertical, 120);
        assert_eq!(adjust(wheel, Toolkit::Chromium, None).v120, Some((0, 48)));
    }

    /// GTK 3 goes a tenth of the value times the height^⅔: what it gets
    /// takes it as far as Olo's apps go (a finger's values, a notch 48).
    #[test]
    fn gtk3_matches_olo() {
        let unit = 300f64.powf(2.0 / 3.0) / 10.0;
        let finger = AxisFrame::new(InputTime::now()).source(AxisSource::Finger).value(Axis::Vertical, 100.0);
        assert!((adjust(finger, Toolkit::Gtk3, Some(300)).axis.1 * unit - 100.0).abs() < 1e-6);
        let wheel = AxisFrame::new(InputTime::now()).source(AxisSource::Wheel).value(Axis::Vertical, 15.0).v120(Axis::Vertical, 120);
        let got = adjust(wheel, Toolkit::Gtk3, Some(300));
        assert!((got.axis.1 * unit - 48.0).abs() < 1e-6);
        // (Its notches it doesn't read; they stay.)
        assert_eq!(got.v120, Some((0, 120)));
    }

    /// A runtime folder given as a relative path is no runtime folder
    /// (the XDG base directory rules), so a kit app's socket is never
    /// looked for under app_server's working folder.
    #[test]
    fn a_relative_runtime_folder_is_not_looked_in() {
        crate::test_panels::isolated(std::thread::current().name().unwrap(), || {
            let pid = std::process::id() as i32;
            std::env::set_current_dir(std::env::temp_dir()).unwrap();
            std::fs::create_dir("relative").unwrap();
            std::fs::write(format!("relative/olo-menus-{pid}.sock"), "").unwrap();
            // SAFETY: the isolated test's own process, no other thread reading the environment.
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", "relative") };
            assert_ne!(toolkit(pid), Toolkit::Olo, "a socket under the working folder was taken for a kit app's");
        });
    }
}

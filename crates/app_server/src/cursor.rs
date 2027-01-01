//! The pointer: Olo's own, Haiku's system cursors (`olo-hvif`), or a
//! cursor theme the person chose instead (Preferences ▸ Appearance ▸
//! Pointer, `Appearance::pointer`: GNOME's Adwaita, KDE's Breeze; read by
//! `olo_xdg::cursors`), drawn at each output's scale and kept once drawn.
//! Named cursors, from our own decorations or from clients over
//! cursor-shape-v1, map onto them.

use olo_sync::Mutex;
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    str::FromStr as _,
    sync::{Arc, OnceLock, mpsc},
};

pub use olo_hvif::cursor::Shape;
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus},
    utils::{Logical, Physical, Point, Transform},
    wayland::compositor,
};

/// Every CSS cursor name (cursor-shape-v1's, and the freedesktop cursor
/// spec's).
pub const NAMES: [&str; 36] = [
    "default",
    "context-menu",
    "help",
    "pointer",
    "progress",
    "wait",
    "cell",
    "crosshair",
    "text",
    "vertical-text",
    "alias",
    "copy",
    "move",
    "no-drop",
    "not-allowed",
    "grab",
    "grabbing",
    "e-resize",
    "n-resize",
    "ne-resize",
    "nw-resize",
    "s-resize",
    "se-resize",
    "sw-resize",
    "w-resize",
    "ew-resize",
    "ns-resize",
    "nesw-resize",
    "nwse-resize",
    "col-resize",
    "row-resize",
    "all-scroll",
    "zoom-in",
    "zoom-out",
    "dnd-ask",
    "all-resize",
];

/// The Haiku cursor for a CSS / cursor-shape-v1 name.
pub fn shape_for(icon: CursorIcon) -> Shape {
    match icon {
        CursorIcon::ContextMenu => Shape::ContextMenu,
        CursorIcon::Help => Shape::Help,
        CursorIcon::Pointer => Shape::FollowLink,
        CursorIcon::Progress | CursorIcon::Wait => Shape::Progress,
        CursorIcon::Cell | CursorIcon::Crosshair => Shape::CrossHair,
        CursorIcon::Text => Shape::IBeam,
        CursorIcon::VerticalText => Shape::IBeamHorizontal,
        CursorIcon::Alias => Shape::CreateLink,
        CursorIcon::Copy => Shape::Copy,
        CursorIcon::Move | CursorIcon::AllScroll => Shape::Move,
        CursorIcon::NoDrop | CursorIcon::NotAllowed => Shape::NotAllowed,
        CursorIcon::Grab => Shape::Grab,
        CursorIcon::Grabbing => Shape::Grabbing,
        CursorIcon::EResize => Shape::ResizeEast,
        CursorIcon::NResize => Shape::ResizeNorth,
        CursorIcon::NeResize => Shape::ResizeNorthEast,
        CursorIcon::NwResize => Shape::ResizeNorthWest,
        CursorIcon::SResize => Shape::ResizeSouth,
        CursorIcon::SeResize => Shape::ResizeSouthEast,
        CursorIcon::SwResize => Shape::ResizeSouthWest,
        CursorIcon::WResize => Shape::ResizeWest,
        CursorIcon::EwResize | CursorIcon::ColResize => Shape::ResizeEastWest,
        CursorIcon::NsResize | CursorIcon::RowResize => Shape::ResizeNorthSouth,
        CursorIcon::NeswResize => Shape::ResizeNorthEastSouthWest,
        CursorIcon::NwseResize => Shape::ResizeNorthWestSouthEast,
        CursorIcon::ZoomIn => Shape::ZoomIn,
        CursorIcon::ZoomOut => Shape::ZoomOut,
        _ => Shape::SystemDefault,
    }
}

/// The theme files and first frames accepted by the worker. Renderers
/// use the frames and the toolkit writer links to the same files.
#[derive(Debug, Default)]
pub struct Look {
    pub theme: String,
    cursors: HashMap<CursorIcon, Arc<ThemeCursor>>,
}

#[derive(Debug)]
struct ThemeCursor {
    path: PathBuf,
    pictures: Vec<(u32, Arc<Image>)>,
}

impl Look {
    fn load(theme: &str) -> Look {
        Self::load_from(&olo_xdg::cursors::icon_dirs(), theme)
    }

    pub(crate) fn load_from(dirs: &[PathBuf], theme: &str) -> Look {
        let files = olo_xdg::cursors::ThemeFiles::new(dirs, theme);
        let mut cursors = HashMap::new();
        let mut read = HashMap::new();
        let mut remaining = 32 * 1024 * 1024;
        for name in NAMES {
            let Ok(icon) = CursorIcon::from_str(name) else { continue };
            let names: Vec<&str> = std::iter::once(icon.name()).chain(icon.alt_names().iter().copied()).collect();
            let Some(path) = files.find(&names) else { continue };
            if let Some(cursor) = read.entry(path.clone()).or_insert_with(|| {
                match ThemeCursor::read(path, &mut remaining) {
                    Ok(cursor) => Some(Arc::new(cursor)),
                    Err(e) => {
                        tracing::warn!(theme, cursor = name, "cursor theme uses the Olo fallback: {e}");
                        None
                    }
                }
            }) {
                cursors.insert(icon, cursor.clone());
            }
        }
        let theme = if cursors.is_empty() { String::new() } else { theme.to_owned() };
        Look { theme, cursors }
    }

    pub(crate) fn file(&self, icon: CursorIcon) -> Option<&Path> {
        self.cursors.get(&icon).map(|c| c.path.as_path())
    }
}

impl ThemeCursor {
    fn read(path: PathBuf, remaining: &mut usize) -> io::Result<Self> {
        let sizes = olo_xdg::cursors::Sizes::read(&path)?;
        let mut pictures = Vec::new();
        for (nominal, image) in sizes.pictures() {
            if *remaining == 0 {
                return Err(io::Error::other("the cursor theme exceeds its picture budget"));
            }
            let image = image?;
            if image.rgba.len() > *remaining {
                *remaining = 0;
                return Err(io::Error::other("the cursor theme exceeds its picture budget"));
            }
            *remaining -= image.rgba.len();
            pictures.push((nominal, Arc::new(Image { size: (image.width, image.height), hotspot: image.hotspot, rgba: image.rgba })));
        }
        Ok(Self { path, pictures })
    }
}

type LoadRequest = (u64, String);

/// Only the latest request waits for the reader. A generation lets the
/// compositor ignore an obsolete result, even after choosing A, B, A.
#[derive(Debug)]
pub struct ThemeWorker {
    latest: Arc<Mutex<Option<LoadRequest>>>,
    wake: mpsc::SyncSender<()>,
    pub generation: u64,
}

impl ThemeWorker {
    pub fn start() -> io::Result<(Self, smithay::reexports::calloop::channel::Channel<(u64, Look)>)> {
        Self::with_reader(Look::load)
    }

    fn with_reader(mut read: impl FnMut(&str) -> Look + Send + 'static) -> io::Result<(Self, smithay::reexports::calloop::channel::Channel<(u64, Look)>)> {
        let (wake, work) = mpsc::sync_channel(1);
        let (send, results) = smithay::reexports::calloop::channel::channel();
        let latest = Arc::new(Mutex::new(None::<LoadRequest>));
        let next = latest.clone();
        std::thread::Builder::new().name("pointer".into()).spawn(move || {
            while work.recv().is_ok() {
                let request = next.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some((generation, theme)) = request
                    && send.send((generation, read(&theme))).is_err()
                {
                    break;
                }
            }
        })?;
        Ok((Self { latest, wake, generation: 0 }, results))
    }

    pub fn request(&mut self, theme: String) {
        self.generation += 1;
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some((self.generation, theme));
        let _ = self.wake.try_send(());
    }
}

#[derive(Default)]
struct Drawn {
    look: Arc<Look>,
    pictures: HashMap<(CursorIcon, u64), Arc<Image>>,
}

fn cache() -> &'static Mutex<Drawn> {
    static CACHE: OnceLock<Mutex<Drawn>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub(crate) fn current_look() -> Arc<Look> {
    cache().lock().unwrap_or_else(|e| e.into_inner()).look.clone()
}

pub fn set_look(new: Look) {
    let old = {
        let mut drawn = cache().lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *drawn, Drawn { look: Arc::new(new), pictures: HashMap::new() })
    };
    drop(old);
}

/// The built-in cursor `status` asks for, if any (none when hidden or
/// when the client draws its own).
pub fn named(status: &CursorImageStatus) -> Option<CursorIcon> {
    match status {
        CursorImageStatus::Named(icon) => Some(*icon),
        _ => None,
    }
}

/// What to draw for the pointer in a screenshot: the built-in cursor,
/// standing in for one a client draws itself; nothing when hidden.
pub fn pictured(status: &CursorImageStatus) -> Option<CursorIcon> {
    match status {
        CursorImageStatus::Hidden => None,
        _ => Some(named(status).unwrap_or(CursorIcon::Default)),
    }
}

/// A client-supplied cursor's hotspot in logical points.
fn surface_hotspot(surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) -> Point<i32, Logical> {
    compositor::with_states(surface, |states| {
        states.data_map.get::<olo_sync::Mutex<CursorImageAttributes>>().map(|a| a.lock().unwrap_or_else(|e| e.into_inner()).hotspot).unwrap_or_default()
    })
}

/// The hotspot from the same named image the renderer uses.
/// A client surface supplies its own hotspot in logical points.
pub fn hotspot(status: &CursorImageStatus, scale: f64, image: Option<&Image>) -> Point<f64, Physical> {
    match status {
        CursorImageStatus::Surface(surface) => surface_hotspot(surface).to_f64().to_physical(scale),
        CursorImageStatus::Named(_) => image.map(|c| (f64::from(c.hotspot.0), f64::from(c.hotspot.1)).into()).unwrap_or_default(),
        CursorImageStatus::Hidden => Point::default(),
    }
}

/// Premultiplied RGBA pixels and the pixel at the pointer position.
#[derive(Debug)]
pub struct Image {
    pub size: (u32, u32),
    pub hotspot: (u32, u32),
    pub rgba: Vec<u8>,
}

/// The same image is used for drawing, hotspot lookup and capture.
/// Theme files were read on the worker before the look was installed.
pub fn image(icon: CursorIcon, scale: f64) -> Arc<Image> {
    let mut drawn = cache().lock().unwrap_or_else(|e| e.into_inner());
    let Drawn { look, pictures } = &mut *drawn;
    pictures.entry((icon, scale.to_bits())).or_insert_with(|| draw(look, icon, scale)).clone()
}

fn draw(look: &Look, icon: CursorIcon, scale: f64) -> Arc<Image> {
    let want = f64::from(olo_xdg::cursors::SIZE) * scale;
    if let Some(cursor) = look.cursors.get(&icon)
        && let Some((_, image)) = cursor.pictures.iter().min_by(|(a, _), (b, _)| {
            (f64::from(*a) - want).abs().total_cmp(&(f64::from(*b) - want).abs()).then(b.cmp(a))
        })
    {
        return image.clone();
    }
    let c = olo_hvif::cursor::render(shape_for(icon), scale);
    Arc::new(Image { size: (c.size, c.size), hotspot: c.hotspot, rgba: c.rgba })
}

/// Each cursor's buffer by name and scale, with the picture it holds.
type Buffers = HashMap<(CursorIcon, u64), (Arc<Image>, MemoryRenderBuffer)>;

thread_local! {
    static BUFFERS: std::cell::RefCell<Buffers> = Default::default();
}

/// `icon` at `scale` as a buffer for the renderer (premultiplied, its
/// texture kept once uploaded, a new one once the look changes), with
/// the picture it holds.
pub fn buffer(icon: CursorIcon, scale: f64) -> (MemoryRenderBuffer, Arc<Image>) {
    let image = image(icon, scale);
    BUFFERS.with_borrow_mut(|b| {
        let kept = b.entry((icon, scale.to_bits())).or_insert_with(|| (image.clone(), made(&image)));
        if !Arc::ptr_eq(&kept.0, &image) {
            *kept = (image.clone(), made(&image));
        }
        (kept.1.clone(), image)
    })
}

fn made(image: &Image) -> MemoryRenderBuffer {
    MemoryRenderBuffer::from_slice(&image.rgba, Fourcc::Abgr8888, (image.size.0 as i32, image.size.1 as i32), 1, Transform::Normal, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn olo_cursors_keep_their_device_pixels() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 121.0 / 120.0] {
            for icon in [CursorIcon::Default, CursorIcon::Text, CursorIcon::Wait] {
                let image = draw(&Look::default(), icon, scale);
                let original = olo_hvif::cursor::render(shape_for(icon), scale);
                assert_eq!(image.size, (original.size, original.size));
                assert_eq!(image.hotspot, original.hotspot);
                assert_eq!(image.rgba, original.rgba);
            }
        }
    }

    #[test]
    fn loading_a_theme_keeps_the_pointer_ready_and_coalesces_choices() {
        use std::time::{Duration, Instant};
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Last/cursors");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("default"), crate::xcursor::file(Shape::Help)).unwrap();
        let dirs = [scratch.path().to_owned()];
        let (entered, reads) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (mut worker, results) = ThemeWorker::with_reader(move |theme| {
            entered.send(theme.to_owned()).unwrap();
            if theme == "First" {
                wait.recv().unwrap();
            }
            Look::load_from(&dirs, theme)
        }).unwrap();

        let mut events = smithay::reexports::calloop::EventLoop::try_new().unwrap();
        events.handle().insert_source(results, |event, _, results: &mut Vec<(u64, Look)>| {
            if let smithay::reexports::calloop::channel::Event::Msg(value) = event {
                results.push(value);
            }
        }).unwrap();
        let guard = Duration::from_secs(30);
        worker.request("First".into());
        assert_eq!(reads.recv_timeout(guard).unwrap(), "First");
        let fallback = draw(&Look::default(), CursorIcon::Default, 1.25);
        assert_eq!(fallback.rgba, olo_hvif::cursor::render(Shape::SystemDefault, 1.25).rgba);
        worker.request("Middle".into());
        worker.request("Last".into());
        release.send(()).unwrap();
        assert_eq!(reads.recv_timeout(guard).unwrap(), "Last");
        let mut finished = Vec::new();
        let deadline = Instant::now() + guard;
        while finished.len() < 2 && Instant::now() < deadline {
            events.dispatch(Some(deadline.saturating_duration_since(Instant::now())), &mut finished).unwrap();
        }
        assert_eq!(finished.len(), 2, "both loads finished");
        assert_eq!(finished[0].0, 1);
        assert_eq!(finished[1].0, worker.generation);
        assert_eq!(draw(&finished[1].1, CursorIcon::Default, 1.0).rgba, olo_hvif::cursor::render(Shape::Help, 1.0).rgba);
    }

    /// A theme chosen is drawn: each name's cursor found by its CSS name
    /// or an old X one, at the size nearest 24 points times the scale.
    /// A missing name uses Olo's cursor. The theme's `wait` and
    /// `progress`, one Haiku cursor, are the theme's two.
    #[test]
    fn a_cursor_theme_is_drawn() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let cursors = root.join("Pretty/cursors");
        std::fs::create_dir_all(&cursors).unwrap();
        std::fs::write(root.join("Pretty/index.theme"), "[Icon Theme]\nName=Pretty\n").unwrap();
        // Olo's own drawings stand in for a theme's, written as Xcursor
        // files (22, 27, 33, 38, 44, 55, 66 and 88 pixels), each under a
        // name that isn't its own: the arrow's file is the help cursor.
        for (name, shape) in [("left_ptr", Shape::Help), ("wait", Shape::ZoomIn), ("progress", Shape::ZoomOut)] {
            std::fs::write(cursors.join(name), crate::xcursor::file(shape)).unwrap();
        }
        let look = Look::load_from(&[root.to_owned()], "Pretty");
        assert_eq!(look.theme, "Pretty");
        for scale in [1.0, 2.0] {
            let c = draw(&look, CursorIcon::Default, scale);
            let help = olo_hvif::cursor::render(Shape::Help, scale);
            assert_eq!((c.size, c.hotspot), ((help.size, help.size), help.hotspot), "the theme's arrow at {scale}");
            assert_eq!(c.rgba, help.rgba);
        }
        // 1.5× wants 36: the nearest picture is 38 pixels. At 1.25×,
        // 30 is equally near 27 and 33, so use the larger picture.
        let c = draw(&look, CursorIcon::Default, 1.5);
        assert_eq!((c.size, c.hotspot), ((38, 38), olo_hvif::cursor::render(Shape::Help, 1.75).hotspot));
        assert_eq!(draw(&look, CursorIcon::Default, 1.25).size, (33, 33));
        let wait = draw(&look, CursorIcon::Wait, 1.0);
        assert_eq!(wait.rgba, olo_hvif::cursor::render(Shape::ZoomIn, 1.0).rgba);
        assert_eq!(draw(&look, CursorIcon::Progress, 1.0).rgba, olo_hvif::cursor::render(Shape::ZoomOut, 1.0).rgba);
        assert_eq!(draw(&look, CursorIcon::Text, 2.0).rgba, olo_hvif::cursor::render(Shape::IBeam, 2.0).rgba, "none in the theme: Olo's");
        // No such theme: Olo's own throughout.
        assert_eq!(draw(&Look::load_from(&[root.to_owned()], "Gone"), CursorIcon::Default, 1.0).rgba, olo_hvif::cursor::render(Shape::SystemDefault, 1.0).rgba);
    }
}

/// Where the pointer is drawn for a frame (`Track::at`): resampled onto
/// the frame clock, as `pace.rs` does for scrolling and Android does for
/// touch. A mouse reports at its own rate (125 Hz, 1000 Hz) against the
/// display's (60, 120 Hz): drawn at the last report's position, one
/// frame got two reports' worth of motion and the next three, and the
/// pointer moved unevenly though the hand didn't. The frame shown at a
/// vblank draws the pointer where it was `LATENCY` before that vblank,
/// interpolated between the reports either side of then; past the last
/// report it goes on at the last velocity, but at most `AHEAD` (an
/// extrapolation a frame long overshot every turn of the hand, 2026-11-01).
/// Nothing while the mouse is still (reports older than `STALE`), or
/// after something warped the pointer. OLO_POINTER_AHEAD=0 draws it at
/// its real position, as before.
#[derive(Debug, Default)]
pub struct Track {
    /// The last reports, oldest first: when (the input clock, monotonic,
    /// the vblanks' too) and where.
    reports: std::collections::VecDeque<(std::time::Duration, Point<f64, Logical>)>,
    /// Reports in the last second (their times), for the rate.
    recent: std::collections::VecDeque<std::time::Duration>,
    /// Gaps over `GAP` within a burst of motion, in the last minute:
    /// when, and how long.
    gaps: std::collections::VecDeque<(std::time::Duration, std::time::Duration)>,
}

/// Reports older than this say nothing about now (the mouse stopped).
const STALE: std::time::Duration = std::time::Duration::from_millis(40);
/// Drawn this far behind the vblank, so the position is interpolated
/// between reports, not guessed, at any report rate of 250 Hz and up.
const LATENCY: std::time::Duration = std::time::Duration::from_millis(4);
/// At most this far past the last report, along its motion.
const AHEAD: std::time::Duration = std::time::Duration::from_millis(4);
const KEPT: usize = 256;
/// Number of recent intervals sampled for `Track::usual` (keeps median O(1)
/// even when `KEPT` holds 32 ms of an 8 kHz mouse).
const USUAL_SAMPLE: usize = 32;
/// The velocity is taken over at least this span of reports: two reports
/// a millisecond apart say little (a 1 kHz mouse's noise).
const VELOCITY_SPAN: std::time::Duration = std::time::Duration::from_millis(6);
/// A gap between reports, while moving, is one worth counting (a 2.4
/// GHz receiver dropping packets, a receiver asleep) when it is longer
/// than this and half as long again as the device's own usual interval
/// (`Track::usual`): a 1 kHz mouse's missing 5 ms, a touchpad's (about
/// 7 ms between its reports, give or take one) a report missed. 5 ms alone counted every report of the P1's
/// touchpad as a gap, 1,100 a minute, 2026-11-17.
const GAP: std::time::Duration = std::time::Duration::from_millis(5);
/// Intervals needed before the usual one is known (a run's first few
/// reports judge nothing).
const USUAL_FROM: usize = 4;
/// Gaps are counted over this long.
const GAP_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

impl Track {
    /// A pointer report: at `at` the pointer was at `pos`.
    pub fn note(&mut self, at: std::time::Duration, pos: Point<f64, Logical>) {
        // Two devices can deliver their reports out of timestamp order.
        // Their motion has already moved the pointer, so begin a new path
        // at its real position. Only the rate counter goes in time order.
        let latest = self.recent.back().copied().or_else(|| self.reports.back().map(|r| r.0));
        if let Some(latest) = latest
            && at < latest
        {
            self.reports.clear();
            self.reports.push_back((at, pos));
            let slot = self.recent.partition_point(|&stamp| stamp <= at);
            self.recent.insert(slot, at);
            self.expire(latest);
            return;
        }
        if let Some(&(last, _)) = self.reports.back()
            && at > last
        {
            let gap = at - last;
            // (A pause of the hand is no gap: only within a run of reports,
            // the one before this gap recent.)
            // (The usual interval only asked for past `GAP`: a mouse's
            // every report isn't.)
            if gap < STALE
                && gap > GAP
                && let Some(usual) = self.usual()
                && gap > usual * 3 / 2
            {
                self.gaps.push_back((at, gap));
            }
        }
        if self.reports.len() == KEPT {
            self.reports.pop_front();
        }
        self.reports.push_back((at, pos));
        self.recent.push_back(at);
        self.expire(at);
    }

    // Activity Monitor keeps asking after the last motion. Expire
    // the counters and keep the samples used for interpolation.
    fn expire(&mut self, at: std::time::Duration) {
        while self.recent.front().is_some_and(|&t| at.saturating_sub(t) > std::time::Duration::from_secs(1)) {
            self.recent.pop_front();
        }
        while self.gaps.front().is_some_and(|&(t, _)| at.saturating_sub(t) > GAP_WINDOW) {
            self.gaps.pop_front();
        }
    }

    /// The usual interval between the reports kept, those of a run of
    /// motion (under `STALE`): their median, once there are `USUAL_FROM`.
    /// Whichever device is moving it sets it (one at a time, as hands go).
    fn usual(&self) -> Option<std::time::Duration> {
        let mut iv = [std::time::Duration::ZERO; USUAL_SAMPLE];
        let mut n = 0;
        let skip = self.reports.len().saturating_sub(USUAL_SAMPLE + 1);
        for (a, b) in self.reports.iter().skip(skip).zip(self.reports.iter().skip(skip + 1)) {
            let d = b.0.saturating_sub(a.0);
            if d < STALE && n < USUAL_SAMPLE {
                iv[n] = d;
                n += 1;
            }
        }
        if n < USUAL_FROM {
            return None;
        }
        let iv = &mut iv[..n];
        iv.sort_unstable();
        Some(iv[n / 2])
    }

    /// The pointer's reports: how many in the last second, how many gaps
    /// in the last minute (reports gone missing, `GAP`), the longest of
    /// them, and the usual interval between reports.
    pub fn health(&mut self, now: std::time::Duration) -> olo_protocol::PointerHealth {
        self.expire(now);
        let interval = self.usual().unwrap_or_default();
        olo_protocol::PointerHealth {
            reports_second: self.recent.len() as u32,
            gaps_minute: self.gaps.len() as u32,
            longest_gap_us: self.gaps.iter().map(|(_, g)| g.as_micros() as u64).max().unwrap_or(0),
            interval_us: interval.as_micros() as u64,
        }
    }

    /// The last report's time and the interval since its predecessor.
    /// A new motion path has a timestamp before it has an interval.
    pub fn last(&self) -> Option<(std::time::Duration, std::time::Duration)> {
        let mut recent = self.reports.iter().rev().map(|(at, _)| *at);
        let last = recent.next()?;
        Some((last, last - recent.next().unwrap_or(last)))
    }

    /// Where the pointer is drawn for a frame shown at `target`, given
    /// where it is now (`now`).
    pub fn at(&self, target: std::time::Duration, now: Point<f64, Logical>) -> Point<f64, Logical> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("OLO_POINTER_AHEAD").is_none_or(|v| v != "0")) {
            return now;
        }
        let n = self.reports.len();
        if n < 2 {
            return now;
        }
        let (t1, p1) = self.reports[n - 1];
        if p1 != now || target <= t1 && t1 - target > STALE || target > t1 && target - t1 > STALE {
            return now;
        }
        let t = target.saturating_sub(LATENCY);
        if t >= t1 {
            // Past the last report: on at its velocity, a little. The
            // velocity over the last `VELOCITY_SPAN` of reports, not the
            // last two (a 1 kHz mouse's two reports a millisecond apart
            // are noise; this made the drawn steps less even than the
            // real ones, 2026-11-01).
            let Some(&(t0, p0)) = self.reports.iter().rev().skip(1).find(|(t, _)| t1.saturating_sub(*t) >= VELOCITY_SPAN).or_else(|| self.reports.front()) else { return now };
            if t1 <= t0 || t1 - t0 > STALE || t1 - t0 < std::time::Duration::from_millis(2) {
                return now;
            }
            let lead = (t - t1).min(AHEAD).as_secs_f64();
            let dt = (t1 - t0).as_secs_f64();
            return Point::from((p1.x + (p1.x - p0.x) / dt * lead, p1.y + (p1.y - p0.y) / dt * lead));
        }
        // Between two reports: where it was then.
        for i in (1..n).rev() {
            let (ta, pa) = self.reports[i - 1];
            let (tb, pb) = self.reports[i];
            if ta <= t && t <= tb {
                if tb == ta {
                    return pb;
                }
                let f = (t - ta).as_secs_f64() / (tb - ta).as_secs_f64();
                return Point::from((pa.x + (pb.x - pa.x) * f, pa.y + (pb.y - pa.y) * f));
            }
        }
        now
    }
}

#[cfg(test)]
mod track_tests {
    use super::*;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn interpolates_between_reports_a_little_behind() {
        let mut t = Track::default();
        t.note(ms(100), Point::from((0.0, 0.0)));
        t.note(ms(108), Point::from((8.0, 0.0)));
        t.note(ms(116), Point::from((16.0, 0.0)));
        // A frame at 118: drawn where it was at 114, between the last two.
        let p = t.at(ms(118), Point::from((16.0, 0.0)));
        assert_eq!((p.x, p.y), (14.0, 0.0));
    }

    #[test]
    fn goes_on_a_little_past_the_last_report() {
        let mut t = Track::default();
        t.note(ms(100), Point::from((0.0, 0.0)));
        t.note(ms(108), Point::from((8.0, 0.0)));
        // At 1 px/ms: a frame at 130 wants 126, 18 ms past the last report: capped at 4 ms.
        let p = t.at(ms(130), Point::from((8.0, 0.0)));
        assert_eq!((p.x, p.y), (12.0, 0.0));
        // A frame at 114 wants 110: 2 ms on.
        let p = t.at(ms(114), Point::from((8.0, 0.0)));
        assert_eq!((p.x, p.y), (10.0, 0.0));
    }

    #[test]
    fn stays_put_when_stopped_or_unsure() {
        let mut t = Track::default();
        let now = Point::from((18.0, 10.0));
        assert_eq!(t.at(ms(112), now), now);
        t.note(ms(100), Point::from((10.0, 10.0)));
        assert_eq!(t.at(ms(112), now), now);
        t.note(ms(108), now);
        assert_eq!(t.at(ms(200), now), now);
        assert_eq!(t.at(ms(112), Point::from((500.0, 500.0))), Point::from((500.0, 500.0)));
        assert_eq!(t.last(), Some((ms(108), ms(8))));
    }

    /// Reports gone missing are counted against the device's own pace:
    /// a touchpad's every report 7 ms apart is none, a mouse's 1 ms
    /// reports gone for 6 ms is one, the touchpad's missing one is one,
    /// and a hand's pause (past `STALE`) is none.
    #[test]
    fn gaps_are_reports_gone_missing_at_the_device_s_own_pace() {
        let us = Duration::from_micros;
        let mut pad = Track::default();
        for i in 0..200u64 {
            pad.note(us(7_000 * i + (i % 3) * 400), Point::from((i as f64, 0.0)));
        }
        assert_eq!(pad.health(us(7_000 * 199 + 400)).gaps_minute, 0, "a touchpad's own pace");
        // (7.4, 7.4 and 6.2 ms apart, over and over.)
        assert_eq!(pad.health(us(7_000 * 199 + 400)).interval_us, 7_400, "its usual interval");
        pad.note(us(7_000 * 199 + 14_000), Point::from((0.0, 0.0)));
        assert_eq!(pad.health(us(7_000 * 199 + 14_000)).gaps_minute, 1, "one report missed");
        pad.note(us(7_000 * 199 + 14_000 + 300_000), Point::from((0.0, 0.0)));
        assert_eq!(pad.health(us(7_000 * 199 + 14_000 + 300_000)).gaps_minute, 1, "a pause");

        let mut mouse = Track::default();
        for i in 0..100u64 {
            mouse.note(us(1_000 * i), Point::from((i as f64, 0.0)));
        }
        mouse.note(us(1_000 * 99 + 4_000), Point::from((0.0, 0.0)));
        assert_eq!(mouse.health(ms(103)).gaps_minute, 0, "4 ms is under GAP");
        mouse.note(us(1_000 * 99 + 4_000 + 6_000), Point::from((0.0, 0.0)));
        assert_eq!(mouse.health(ms(109)).gaps_minute, 1, "a 1 kHz mouse's 6 ms");
        // A run's first reports judge nothing.
        let mut new = Track::default();
        new.note(us(0), Point::from((0.0, 0.0)));
        new.note(us(20_000), Point::from((0.0, 0.0)));
        assert_eq!(new.health(ms(20)).gaps_minute, 0);
    }

    #[test]
    fn a_late_pointer_report_starts_a_new_motion_path() {
        let mut t = Track::default();
        let actual = Point::from((24.0, 0.0));
        t.note(ms(100), Point::from((0.0, 0.0)));
        t.note(ms(108), Point::from((8.0, 0.0)));
        // An older report from a second pointer arrives before the frame.
        t.note(ms(104), actual);
        assert_eq!(t.last(), Some((ms(104), Duration::ZERO)));
        assert_eq!(t.at(ms(110), actual), actual);
        assert_eq!(t.health(ms(110)).reports_second, 3);
        t.note(ms(112), Point::from((32.0, 0.0)));
        assert_eq!(t.last(), Some((ms(112), ms(8))));
        assert_eq!(t.health(ms(1105)).reports_second, 2, "only 108 and 112 ms are still in the last second");
    }

    #[test]
    fn pointer_counts_age_while_the_mouse_is_still() {
        let mut track = Track::default();
        for at in [1, 2, 3, 4, 5, 16, 17, 23] {
            track.note(ms(at), Point::from((at as f64, 0.0)));
        }
        let sample = |h: olo_protocol::PointerHealth| (h.reports_second, h.gaps_minute, h.longest_gap_us);
        assert_eq!(sample(track.health(ms(23))), (8, 2, 11_000));
        assert_eq!(sample(track.health(ms(1_010))), (3, 2, 11_000));
        assert_eq!(sample(track.health(ms(1_030))), (0, 2, 11_000));
        assert_eq!(sample(track.health(ms(60_020))), (0, 1, 6_000));
        let idle = track.health(ms(60_025));
        assert_eq!(idle.interval_us, 1_000);
        assert_eq!(sample(idle), (0, 0, 0));
    }

    #[test]
    fn interpolates_and_extrapolates_at_8khz() {
        let us = Duration::from_micros;
        let mut t = Track::default();
        // 80 reports at 8 kHz (125 µs apart) = 10 ms of history, moving at 1 px/ms.
        for i in 0..=80u64 {
            t.note(us(100_000 + 125 * i), Point::from((0.125 * i as f64, 0.0)));
        }
        let now = Point::from((10.0, 0.0));
        // Frame target at 110 ms wants 106 ms (4 ms behind latest report): must interpolate
        // cleanly at 6.0 instead of falling back to `now` (10.0).
        let p = t.at(us(110_000), now);
        assert!((p.x - 6.0).abs() < 1e-6, "expected 6.0, got {}", p.x);
        // Frame target at 116 ms wants 112 ms (2 ms ahead of latest report at 110 ms):
        // must extrapolate smoothly at 12.0 using >= VELOCITY_SPAN (6 ms) of 8 kHz history.
        let p = t.at(us(116_000), now);
        assert!((p.x - 12.0).abs() < 1e-6, "expected 12.0, got {}", p.x);
        assert_eq!(t.health(ms(110)).interval_us, 125);
        assert_eq!(t.health(ms(110)).gaps_minute, 0);
    }

    /// What a report costs to note (release: `cargo test --release -p
    /// olo-app-server note_costs -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn note_costs() {
        let mut t = Track::default();
        let n = 2_000_000u64;
        let start = std::time::Instant::now();
        for i in 0..n {
            // A 1 kHz mouse, a report missing every 64.
            let at = Duration::from_micros(1_000 * i + if i % 64 == 0 { 3_000 } else { 0 });
            t.note(at, Point::from((i as f64, 0.0)));
        }
        let each = start.elapsed().as_nanos() as f64 / n as f64;
        println!("note: {each:.1} ns a mouse's report; {} gaps", t.health(ms(n)).gaps_minute);
        // A touchpad: 7 ms apart, each past `GAP`, so each asks the usual.
        let mut t = Track::default();
        let start = std::time::Instant::now();
        for i in 0..n {
            t.note(Duration::from_micros(7_000 * i + (i % 3) * 400), Point::from((i as f64, 0.0)));
        }
        let each = start.elapsed().as_nanos() as f64 / n as f64;
        println!("note: {each:.1} ns a touchpad's report; {} gaps", t.health(ms(7 * n)).gaps_minute);
    }
}

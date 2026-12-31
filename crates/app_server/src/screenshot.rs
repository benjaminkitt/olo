//! Screenshots: `Request::Screenshot` (the Screenshot app, tsession) and
//! app_server's own (the screen saver's picture of the desktop).
//!
//! A request becomes a [`Shot`] for one output; the backend takes it with
//! that output's next frame ([`take`]: rendered offscreen and read back,
//! the only part that needs the GPU) and a thread draws the pointer in,
//! encodes the PNG and renames the finished file into place. The requester
//! gets a reply once the file is on disk.
//! A shot can be withdrawn ([`withdraw`]) after its frame has taken it:
//! the screen saver's picture of the desktop, as the screen locks.

use std::{
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
};

use olo_protocol::{ImageFormat, Reply};
use smithay::{
    backend::renderer::{
        Color32F, ExportMem, ImportAll, ImportMem, Offscreen, Renderer,
        element::{AsRenderElements, Kind},
    },
    desktop::{Space, space::SpaceElement},
    output::Output,
    utils::{Logical, Point, Rectangle},
};
use tracing::warn;

use crate::{
    ipc::{Conn, IpcState},
    render::CustomRenderElements,
    shell::{WindowElement, WindowRenderElement},
    state::{AnvilState, Backend},
};

pub struct Shot {
    pub path: PathBuf,
    /// Who to answer (none for app_server's own).
    pub conn: Option<Rc<Conn>>,
    /// The output whose frame takes it (the window's, for a window).
    pub output: Option<String>,
    pub window: Option<u64>,
    pub border: bool,
    pub pointer: bool,
    pub format: ImageFormat,
    /// Headless: the screen's own buffer, not a picture drawn for it.
    pub as_shown: bool,
    /// Once [`withdraw`] sets it, the picture never appears.
    pub withdrawn: Option<Withdrawn>,
}

/// The saver and its save thread share the names still in use. Only the
/// thread that created a staging file can give it to the saver to remove.
#[derive(Debug, Default)]
pub struct Publication {
    withdrawn: bool,
    part: Option<PathBuf>,
}

pub type Withdrawn = Arc<Mutex<Publication>>;

/// What a withdrawn shot's requester is told.
const WITHDRAWN: &str = "the picture was withdrawn";

fn remove_picture(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!(kind = ?error.kind(), "could not remove a screen saver picture");
    }
}

/// Stop publication and unlink the file even if its writer is still busy.
/// The saver may already have read and removed a finished picture.
pub fn withdraw(withdrawn: &Withdrawn, path: &Path) {
    let mut state = withdrawn.lock().unwrap_or_else(PoisonError::into_inner);
    state.withdrawn = true;
    if let Some(part) = state.part.take() {
        remove_picture(&part);
    }
    remove_picture(path);
}

/// Protect the two changes to the directory. Between them, use the open
/// file alone so locking the screen never waits for the pixels to be written.
fn publish(part: &Path, path: &Path, withdrawn: &Withdrawn, write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = {
        let mut state = withdrawn.lock().unwrap_or_else(PoisonError::into_inner);
        if state.withdrawn {
            return Err(WITHDRAWN.into());
        }
        let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(part).map_err(|e| e.to_string())?;
        state.part = Some(part.to_owned());
        file
    };
    let written = write(&mut file);
    drop(file);
    let mut state = withdrawn.lock().unwrap_or_else(PoisonError::into_inner);
    if state.withdrawn {
        return Err(WITHDRAWN.into());
    }
    state.part = None;
    written.and_then(|()| std::fs::rename(part, path)).map_err(|error| {
        remove_picture(part);
        error.to_string()
    })
}

/// Finish encoding before creating a picture the saver can withdraw.
fn encoded_png(img: image::RgbaImage, scale: f64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    olo_xdg::write_screenshot_png(&mut bytes, img.dimensions(), &img, scale).map_err(|e| e.to_string())?;
    Ok(bytes)
}

/// An `ImageFormat::Rgba` file needs only a header ahead of the pixels
/// we already have. A second copy of a 5120 × 2880 screen cost 56 MiB.
fn write_rgba(mut file: impl Write, img: &image::RgbaImage) -> std::io::Result<()> {
    file.write_all(&img.width().to_le_bytes())?;
    file.write_all(&img.height().to_le_bytes())?;
    file.write_all(img.as_raw())
}

/// Each writer owns a private file beside the destination until the rename.
/// Dropping it after a write or rename error removes only that writer's file.
fn save_picture(path: &Path, format: ImageFormat, img: image::RgbaImage, scale: f64) -> Result<(), String> {
    let dir = path.parent().ok_or("missing screenshot file name")?;
    let mut part = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    match format {
        ImageFormat::Png => {
            let mut writer = std::io::BufWriter::new(part.as_file_mut());
            olo_xdg::write_screenshot_png(&mut writer, img.dimensions(), &img, scale).map_err(|e| e.to_string())?;
            writer.flush().map_err(|e| e.to_string())?;
        }
        ImageFormat::Rgba => write_rgba(part.as_file_mut(), &img).map_err(|e| e.to_string())?,
    }
    part.persist(path).map(|_| ()).map_err(|e| e.error.to_string())
}

#[test]
fn an_rgba_file_has_little_endian_dimensions_then_the_pixels() {
    let img = image::RgbaImage::from_raw(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
    let mut file = Vec::new();
    write_rgba(&mut file, &img).unwrap();
    assert_eq!(file, [2, 0, 0, 0, 1, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(write_rgba(&mut file[..15], &img).is_err());
}

impl Shot {
    pub fn reads_display(&self) -> bool {
        self.as_shown && self.window.is_none()
    }

    /// The whole of whichever output draws next.
    pub fn screen(path: PathBuf) -> Shot {
        Shot { path, conn: None, output: None, window: None, border: true, pointer: false, format: ImageFormat::Png, as_shown: false, withdrawn: None }
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    /// A lit mirror also draws its source's frame when the source panel
    /// is dark at zero brightness.
    pub(crate) fn can_capture_display(&self, output: &Output) -> bool {
        let lit = |o: &Output| !self.displays_off.contains(o) && self.backend_data.output_on(o);
        lit(output) || (!self.displays_off.contains(output) && self.mirrors.iter().any(|m| lit(m) && crate::render::mirror_source(m).as_ref() == Some(output)))
    }

    /// The display a screenshot that names none is of: the pointer's, or
    /// another when that one can't be captured.
    pub(crate) fn display_to_capture(&self) -> Option<String> {
        let at = self.pointer.current_location();
        self.space.output_under(at).chain(self.space.outputs()).find(|o| self.can_capture_display(o)).map(Output::name)
    }

    /// Queue a screenshot for the right output's next frame.
    pub fn request_screenshot(&mut self, mut shot: Shot) -> Result<(), String> {
        if let Some(id) = shot.window {
            let window = self.space.elements().find(|w| w.id() == id).ok_or("no such window on screen")?;
            let geo = self.space.element_geometry(window).ok_or("no such window on screen")?;
            // The output that shows most of it.
            shot.output = self.space.outputs().filter(|o| self.can_capture_display(o)).filter_map(|o| Some((o, self.space.output_geometry(o)?.intersection(geo)?))).max_by_key(|(_, r)| r.size.w * r.size.h).map(|(o, _)| o.name());
            if shot.output.is_none() {
                return Err("the window is off screen".into());
            }
        } else if let Some(name) = &shot.output {
            let output = self.space.outputs().chain(&self.mirrors).find(|o| &o.name() == name).ok_or_else(|| format!("no output {name}"))?;
            // (It draws no frame to take it from: the request would wait
            // until it's back on, and then show what it wasn't asked for.)
            if !self.can_capture_display(output) {
                return Err(format!("{name} is switched off"));
            }
        } else {
            shot.output = Some(self.display_to_capture().ok_or("no display to capture")?);
        }
        self.ipc.pending_screenshots.push(shot);
        Ok(())
    }
}

impl IpcState {
    /// The display went away or was switched off. A later frame could
    /// belong to a different display with the same name.
    pub fn end_display_captures(&mut self, name: &str) {
        self.recording.take_if(|r| r.output.as_deref() == Some(name));
        let (theirs, rest) = std::mem::take(&mut self.pending_screenshots).into_iter().partition(|s: &Shot| s.output.as_deref() == Some(name));
        self.pending_screenshots = rest;
        for shot in theirs {
            if let Some(conn) = shot.conn {
                conn.send(&Reply::Error { message: format!("{name} is no longer available") });
            }
        }
    }

    /// The shots `output`'s frame should take.
    pub fn shots_for(&mut self, output: &Output) -> Vec<Shot> {
        self.take_shots(output, |_| true)
    }

    /// Headless displays read the display buffer and draw offscreen
    /// pictures at different points in the frame.
    pub fn take_shots(&mut self, output: &Output, take: impl Fn(&Shot) -> bool) -> Vec<Shot> {
        if self.pending_screenshots.is_empty() {
            return Vec::new();
        }
        let name = output.name();
        self.pending_screenshots.extract_if(.., |s| s.output.as_ref().is_none_or(|o| *o == name) && take(s)).collect()
    }
}

/// A shot drawn, its pixels on their way back from the GPU ([`start`]):
/// [`finish`] takes them and saves it.
pub struct Pending<M> {
    shot: Shot,
    scale: f64,
    readback: Result<crate::render::Readback<M>, String>,
    cursor: Option<CapturedCursor>,
}

#[cfg(feature = "udev")]
impl<M> Pending<M> {
    pub(crate) fn failed(self, ipc: &mut IpcState, why: &str) {
        let message = self.readback.err().unwrap_or_else(|| why.to_owned());
        save(ipc, self.shot, Err(message), self.scale, None);
    }
}

/// Take `shot` with `output`'s renderer and hand it to a thread to save,
/// waiting for the GPU on the nested desktop.
#[allow(clippy::too_many_arguments)]
pub fn take<R, T>(
    ipc: &mut IpcState,
    shot: Shot,
    renderer: &mut R,
    output: &Output,
    space: &Space<WindowElement>,
    overlays: Vec<CustomRenderElements<R>>,
    overview: Option<&crate::overview::Overview>,
    clear_color: Color32F,
    locked: bool,
    pointer: (Point<f64, Logical>, Option<smithay::input::pointer::CursorIcon>),
) where
    R: Renderer + ImportAll + ImportMem + Offscreen<T> + ExportMem,
    T: Clone + 'static,
    R::TextureId: Clone + Send + 'static,
    R::Error: std::fmt::Display,
{
    let pending = start(shot, renderer, output, space, overlays, overview, clear_color, locked, pointer);
    finish(ipc, renderer, pending);
}

/// Draw `shot` with `output`'s renderer and ask for its pixels, without
/// waiting for them ([`finish`] once a fence says the GPU is
/// done, so a shot doesn't hold app_server's loop). `overlays` are what the
/// backend draws over the windows (the lock screen, the twitcher), for
/// whole-screen shots.
#[allow(clippy::too_many_arguments)]
pub fn start<R, T>(
    shot: Shot,
    renderer: &mut R,
    output: &Output,
    space: &Space<WindowElement>,
    mut overlays: Vec<CustomRenderElements<R>>,
    overview: Option<&crate::overview::Overview>,
    clear_color: Color32F,
    locked: bool,
    (pointer, shape): (Point<f64, Logical>, Option<smithay::input::pointer::CursorIcon>),
) -> Pending<R::TextureMapping>
where
    R: Renderer + ImportAll + ImportMem + Offscreen<T> + ExportMem,
    T: Clone + 'static,
    R::TextureId: Clone + Send + 'static,
    R::Error: std::fmt::Display,
{
    let icon = shape.filter(|_| shot.pointer && !locked);
    let source = if shot.window.is_none() && icon.is_some() { crate::render::mirror_source(output) } else { None };
    let scene = source.as_ref().unwrap_or(output);
    let scale = scene.current_scale().fractional_scale();
    let output_scale = output.current_scale().fractional_scale();
    let area = space.output_geometry(scene).unwrap_or_default();
    // Fit and clip the pointer with the windows. Even at 1x it can
    // extend into a mirror's margins if the save worker adds it later.
    let fitted = source.as_ref().is_some_and(|s| crate::capture::size(s) != crate::capture::size(output));
    if fitted && let Some(icon) = icon.filter(|_| area.to_f64().contains(pointer)) {
        let (buffer, image) = crate::cursor::buffer(icon, scale);
        let hotspot = Point::from((f64::from(image.hotspot.0), f64::from(image.hotspot.1)));
        let corner = (pointer - area.loc.to_f64()).to_physical(scale) - hotspot;
        let size = (image.size.0 as i32, image.size.1 as i32);
        let Some(cursor) = crate::render::picture(renderer, corner, &buffer, size, None, Kind::Cursor) else {
            return Pending { shot, scale: output_scale, readback: Err("could not draw the pointer".into()), cursor: None };
        };
        overlays.insert(0, CustomRenderElements::Pointer(cursor.into()));
    }
    let started = match shot.window {
        _ if shot.window.is_some() && locked => Err("the screen is locked".to_owned()),
        Some(id) => capture_window(renderer, space, id, scale, shot.border),
        None => crate::render::capture_start(renderer, output, space, overlays, overview, clear_color, locked).map(|r| (r, area)),
    };
    let mut cursor = None;
    let readback = started.map(|(r, rect)| {
        if !fitted && let Some(icon) = icon.filter(|_| rect.to_f64().contains(pointer)) {
            let at = (pointer - rect.loc.to_f64()).to_physical(scale);
            cursor = Some((at, crate::cursor::image(icon, scale)));
        }
        r
    });
    Pending { shot, scale: output_scale, readback, cursor }
}

/// Take a started shot's pixels (at once if the GPU is done) and hand it
/// to a thread to save.
pub fn finish<R>(ipc: &mut IpcState, renderer: &mut R, pending: Pending<R::TextureMapping>)
where
    R: ExportMem,
    R::Error: std::fmt::Display,
{
    let Pending { shot, scale, readback, cursor } = pending;
    let captured = readback.and_then(|r| crate::render::offscreen_finish(renderer, r)).map(|img| (img, cursor));
    save(ipc, shot, captured, scale, None);
}

/// Render one window, alone over transparency: its tab and border too
/// with `border` (the tab's shape is kept), or only what the client drew.
fn capture_window<R, T>(renderer: &mut R, space: &Space<WindowElement>, id: u64, scale: f64, border: bool) -> Result<(crate::render::Readback<R::TextureMapping>, Rectangle<i32, Logical>), String>
where
    R: Renderer + ImportAll + ImportMem + Offscreen<T> + ExportMem,
    T: Clone + 'static,
    R::TextureId: Clone + Send + 'static,
    R::Error: std::fmt::Display,
{
    let window = space.elements().find(|w| w.id() == id).ok_or("no such window on screen")?;
    let at = space.element_location(window).ok_or("no such window on screen")?;
    let geo = SpaceElement::geometry(window);
    // Where the element draws from, as Space does it.
    let origin = at - geo.loc;
    let rect = if border || !window.decorated() { Rectangle::new(at, geo.size) } else { Rectangle::new(origin + crate::shell::deco::content_offset(), window.content_size()) };
    let location = (origin - rect.loc).to_f64().to_physical(scale).to_i32_round();
    // Whole, though it is behind others in its group (marked so again
    // before the next frame).
    window.decoration().behind = false;
    let elements: Vec<WindowRenderElement<R>> = window.render_elements(renderer, location, scale.into(), 1.0);
    let size = rect.size.to_f64().to_physical(scale).to_i32_round();
    let readback = crate::render::offscreen_start(renderer, size, scale, &elements, Color32F::TRANSPARENT)?;
    Ok((readback, rect))
}

/// Keep the cursor from the frame we captured even if the theme changes
/// before the save worker draws it into the picture.
type CapturedCursor = (Point<f64, smithay::utils::Physical>, std::sync::Arc<crate::cursor::Image>);
type Captured = (image::RgbaImage, Option<CapturedCursor>);

/// Draw the pointer in, encode and write on a thread; answer when done.
/// A picture already taken (headless's screen as it is), saved and
/// answered as a screenshot is.
pub fn save_taken(ipc: &mut IpcState, shot: Shot, img: Result<image::RgbaImage, String>, scale: f64, gains: Option<[f64; 3]>, hdr: bool) {
    // A headless output has no CRTC to apply the scan-out ramps. Only an
    // explicit picture of the display signal includes them.
    save(ipc, shot, img.map(|i| (i, None)), scale, gains.filter(|g| *g != [1.0; 3]).map(|g| (g, hdr)));
}

fn save(ipc: &mut IpcState, shot: Shot, captured: Result<Captured, String>, scale: f64, scanout: Option<([f64; 3], bool)>) {
    let (mut img, cursor) = match captured {
        Ok(c) => c,
        Err(message) => {
            warn!(%message, "screenshot failed");
            if let Some(conn) = shot.conn {
                conn.send(&Reply::Error { message });
            }
            return;
        }
    };
    // (Withdrawn while its frame was read back: not even encoded. While
    // `withdraw` holds the lock, the save thread decides.)
    if shot.withdrawn.as_ref().is_some_and(|w| w.try_lock().is_ok_and(|state| state.withdrawn)) {
        if let Some(conn) = shot.conn {
            conn.send(&Reply::Error { message: WITHDRAWN.into() });
        }
        return;
    }
    let (id, done) = ipc.saving(shot.conn);
    let (path, format, withdrawn) = (shot.path, shot.format, shot.withdrawn);
    std::thread::Builder::new()
        .name("screenshot".into())
        .spawn(move || {
            if let Some((at, image)) = cursor {
                draw_cursor(&mut img, at, &image);
            }
            unpremultiply(&mut img);
            if let Some((gains, hdr)) = scanout {
                let ramps = if hdr { crate::night::ramps_pq(256, gains) } else { crate::night::ramps(256, gains) };
                for pixel in img.pixels_mut() {
                    for (v, ramp) in pixel.0.iter_mut().zip(&ramps) {
                        *v = ((u32::from(ramp[*v as usize]) + 128) / 257) as u8;
                    }
                }
            }
            let res = if let Some(withdrawn) = &withdrawn {
                let mut part = path.clone().into_os_string();
                part.push(".part");
                let part = PathBuf::from(part);
                match format {
                    ImageFormat::Png => encoded_png(img, scale).and_then(|bytes| publish(&part, &path, withdrawn, |file| file.write_all(&bytes))),
                    ImageFormat::Rgba => publish(&part, &path, withdrawn, |file| write_rgba(file, &img)),
                }
            } else {
                save_picture(&path, format, img, scale)
            };
            if let Some(tx) = done {
                let _ = tx.send((id, res));
            }
        })
        .expect("thread");
}

/// Frames being recorded (`Request::Record`): a worker saves each one
/// unlike the one before.
pub struct Recording {
    pub output: Option<String>,
    left: u32,
    started: std::time::Instant,
    tx: std::sync::mpsc::Sender<(u32, u128, image::RgbaImage)>,
    n: u32,
}

impl Recording {
    pub fn start(path: PathBuf, frames: u32, output: Option<String>) -> Recording {
        let (tx, rx) = std::sync::mpsc::channel::<(u32, u128, image::RgbaImage)>();
        let _ = std::fs::create_dir_all(&path);
        std::thread::Builder::new()
            .name("recording".into())
            .spawn(move || {
                let mut last: Option<image::RgbaImage> = None;
                for (n, ms, mut img) in rx {
                    if last.as_ref() == Some(&img) {
                        continue;
                    }
                    last = Some(img.clone());
                    unpremultiply(&mut img);
                    if let Err(e) = img.save(path.join(format!("{n:04}-{ms}.png"))) {
                        warn!(%e, "recording: can't save a frame");
                    }
                }
            })
            .expect("thread");
        Recording { output, left: frames, started: std::time::Instant::now(), tx, n: 0 }
    }

    /// Record `img`; false once the last is in.
    pub fn add(&mut self, img: image::RgbaImage) -> bool {
        let _ = self.tx.send((self.n, self.started.elapsed().as_millis(), img));
        self.n += 1;
        self.left = self.left.saturating_sub(1);
        self.left > 0
    }
}

/// GL hands back premultiplied pixels; PNG wants them straight.
fn unpremultiply(img: &mut image::RgbaImage) {
    for p in img.pixels_mut() {
        let a = p.0[3] as u32;
        if a != 0 && a != 255 {
            for k in 0..3 {
                p.0[k] = (p.0[k] as u32 * 255 / a).min(255) as u8;
            }
        }
    }
}

/// The pointer (premultiplied, as `img` is) over `img`.
fn draw_cursor(img: &mut image::RgbaImage, at: Point<f64, smithay::utils::Physical>, c: &crate::cursor::Image) {
    let (x0, y0) = ((at.x - f64::from(c.hotspot.0)).round() as i64, (at.y - f64::from(c.hotspot.1)).round() as i64);
    for y in 0..i64::from(c.size.1) {
        for x in 0..i64::from(c.size.0) {
            let (dx, dy) = (x0 + x, y0 + y);
            if dx < 0 || dy < 0 || dx >= img.width() as i64 || dy >= img.height() as i64 {
                continue;
            }
            let i = ((y * i64::from(c.size.0) + x) * 4) as usize;
            let src = &c.rgba[i..i + 4];
            let a = src[3] as u32;
            if a == 0 {
                continue;
            }
            let dst = img.get_pixel_mut(dx as u32, dy as u32);
            for (d, &s) in dst.0.iter_mut().zip(src).take(3) {
                *d = (s as u32 + *d as u32 * (255 - a) / 255).min(255) as u8;
            }
            dst.0[3] = (a + dst.0[3] as u32 * (255 - a) / 255).min(255) as u8;
        }
    }
}

#[cfg(all(test, feature = "udev"))]
mod tests {
    use super::*;
    use std::{io::BufRead, os::fd::AsRawFd, time::Instant};

    #[test]
    fn a_screenshot_rounds_the_cursor_corner() {
        // At 1.5x the crosshair's corner is at (-13.5, -13.5). Mark only its hotspot.
        let mut cursor = crate::cursor::Image { size: (33, 33), hotspot: (15, 15), rgba: vec![0; 33 * 33 * 4] };
        let at = (15 * 33 + 15) * 4;
        cursor.rgba[at..at + 4].fill(255);
        let mut image = image::RgbaImage::new(4, 4);
        draw_cursor(&mut image, (1.5, 1.5).into(), &cursor);
        assert_eq!(image.get_pixel(1, 1).0, [255; 4]);
    }

    #[test]
    fn a_pending_picture_ends_with_its_display() {
        use crate::test_panels::{Rig, isolated};

        isolated("screenshot::tests::a_pending_picture_ends_with_its_display", || {
            let mut rig = Rig::start();
            let output = &rig.panels[1];
            let dir = crate::test_panels::test_dir::new("shots.");
            let shot = Shot { output: Some(output.name()), as_shown: true, ..Shot::screen(dir.path().join("display.png")) };
            rig.state.request_screenshot(shot).unwrap();
            rig.state.test_display_gone(output);
            assert!(rig.state.ipc.shots_for(output).is_empty());
        });
    }

    #[test]
    fn simultaneous_screenshots_publish_whole_pictures_and_keep_other_files() {
        use crate::test_panels::{Rig, isolated, ready};
        use std::os::unix::fs::PermissionsExt;

        isolated("screenshot::tests::simultaneous_screenshots_publish_whole_pictures_and_keep_other_files", || {
            let mut rig = Rig::start();
            let dir = crate::test_panels::test_dir::new("shots.");
            let path = dir.path().join("screen");
            let part = dir.path().join("screen.part");
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let mut answers = std::io::BufReader::new(peer);
            let start = |rig: &mut Rig, format| {
                let shot = Shot { conn: Some(conn.clone()), format, ..Shot::screen(path.clone()) };
                let image = image::RgbaImage::from_pixel(64, 48, image::Rgba([1, 2, 3, 255]));
                save_taken(&mut rig.state.ipc, shot, Ok(image), 2.0, None, false);
            };
            let mut answer = |rig: &mut Rig| -> Reply {
                rig.until("the screenshot did not finish", |_| !answers.buffer().is_empty() || ready(answers.get_ref().as_raw_fd(), 0));
                let mut line = String::new();
                answers.read_line(&mut line).unwrap();
                serde_json::from_str(&line).unwrap()
            };

            std::fs::write(&part, b"keep this").unwrap();
            for format in [ImageFormat::Png, ImageFormat::Rgba] {
                start(&mut rig, format);
                start(&mut rig, format);
                assert_eq!([answer(&mut rig), answer(&mut rig)], [Reply::Ok, Reply::Ok]);
                let bytes = std::fs::read(&path).unwrap();
                let pixels = match format {
                    ImageFormat::Png => {
                        assert_eq!(olo_xdg::png_size(std::io::Cursor::new(&bytes)).unwrap().per_metre, Some((7559, 7559)));
                        image::load_from_memory(&bytes).unwrap().into_rgba8().into_raw()
                    }
                    ImageFormat::Rgba => bytes[8..].to_vec(),
                };
                assert!(pixels == [1, 2, 3, 255].repeat(64 * 48));
                assert_eq!(std::fs::read(&part).unwrap(), b"keep this");
                assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
            }
            std::fs::remove_file(&path).unwrap();
            std::fs::remove_file(&part).unwrap();
            std::fs::create_dir(&path).unwrap();
            start(&mut rig, ImageFormat::Png);
            assert!(matches!(answer(&mut rig), Reply::Error { .. }));
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "a failed rename left a staging file");
        });
    }

    #[test]
    fn a_saver_never_reuses_or_removes_an_occupied_part() {
        let dir = crate::test_panels::test_dir::new("shots.");
        let path = dir.path().join("desktop.png");
        let part = dir.path().join("desktop.png.part");
        std::fs::write(&part, b"already here").unwrap();
        let shot = Withdrawn::default();
        let saved = publish(&part, &path, &shot, |file| file.write_all(b"picture"));
        withdraw(&shot, &path);
        assert!(saved.is_err(), "overwrote an existing file");
        assert_eq!(std::fs::read(&part).unwrap(), b"already here");
        assert!(!path.exists());
    }

    /// Lens and Flip showed the pointer's display on every display: what
    /// was open on a laptop came up on the projector beside it.
    #[test]
    fn a_saver_is_told_which_display_its_picture_is_of() {
        use crate::test_panels::{Rig, WIDTH, isolated_with_env};
        let case = "screenshot::tests::a_saver_is_told_which_display_its_picture_is_of";
        isolated_with_env(case, &[("WAYLAND_DISPLAY", "wayland-test")], || {
            for (n, x) in [(0, 10), (1, WIDTH + 10)] {
                let mut rig = Rig::start();
                let state = &mut rig.state;
                state.saver.use_test_launches();
                state.settings.screen_saver.module = "Lens".into();
                assert!(state.synthetic_input(olo_protocol::SyntheticEvent::Move { x: f64::from(x), y: 10.0 }));
                state.start_screen_saver(crate::saver::Start::Test);
                let args = state.saver.test_launches().last().unwrap();
                let told = args.iter().position(|a| a == "--desktop-of").map(|at| args[at + 1].clone());
                assert_eq!(told, Some(rig.panels[n].name()));
                assert_eq!(state.ipc.pending_screenshots.last().unwrap().output, told, "the picture is of another display");
            }
        });
    }

    #[test]
    fn reloading_the_server_withdraws_an_unread_saver_picture() {
        use crate::test_panels::{Rig, isolated_with_env};

        let case = "screenshot::tests::reloading_the_server_withdraws_an_unread_saver_picture";
        isolated_with_env(case, &[("WAYLAND_DISPLAY", "wayland-saver"), ("OLO_SESSION_PID", "sample")], || {
            let mut rig = Rig::start();
            rig.state.saver.use_test_launches();
            rig.state.settings.screen_saver.module = "Flip".into();
            rig.state.start_screen_saver(crate::saver::Start::Test);
            let shot = rig.state.ipc.shots_for(&rig.panels[0]).pop().unwrap();
            let token = shot.withdrawn.unwrap();
            let path = shot.path;
            let part = path.with_extension("png.part");
            let saved = publish(&part, &path, &token, |file| {
                file.write_all(b"first half")?;
                // The normal server loop saves the handover and returns
                // without an input event to dismiss the saver.
                rig.state.save_handover();
                drop(rig);
                assert!(!part.exists());
                file.write_all(b"second half")
            });
            assert_eq!(saved.unwrap_err(), WITHDRAWN);
            assert!(!part.exists() && !path.exists());
        });
    }

    #[test]
    fn locking_can_withdraw_a_picture_in_the_middle_of_a_write() {
        use crate::test_panels::{Rig, isolated_with_env};
        use smithay::reexports::wayland_server::backend::DisconnectReason;

        let case = "screenshot::tests::locking_can_withdraw_a_picture_in_the_middle_of_a_write";
        isolated_with_env(case, &[("WAYLAND_DISPLAY", "wayland-test")], || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let state = &mut rig.state;
            state.saver.use_test_launches();
            state.settings.screen_saver.module = "Flip".into();
            state.commands.push(olo_protocol::shortcuts::CommandShortcut { name: "Read".into(), command: "olo-styled-edit".into(), keys: vec!["Ctrl+Alt+Y U".into()], ..Default::default() });
            state.runnable_commands.push(true);
            state.rebind_keys();
            state.press_physical(&[29, 56, 21]); // Ctrl+Alt+Y
            assert!(state.keymap.chord_waiting().is_some());
            state.start_screen_saver(crate::saver::Start::Test);
            let shot = state.ipc.shots_for(&rig.panels[0]).pop().expect("Flip requested a desktop picture");
            let token = shot.withdrawn.unwrap();
            let path = shot.path;
            let part = path.with_extension("png.part");
            let saved = publish(&part, &path, &token, |file| {
                file.write_all(b"first half")?;
                assert!(token.try_lock().is_ok(), "locking the screen would wait for the write");
                state.lock_screen();
                assert!(state.lock.locked() && state.saver.running());
                assert!(state.keymap.chord_waiting().is_none());
                assert!(!part.exists() && !path.exists());
                file.write_all(b"second half")
            });
            assert_eq!(saved.unwrap_err(), WITHDRAWN);
            assert!(!part.exists() && !path.exists());
            let launches = state.saver.test_launches();
            assert_eq!(launches.len(), 2);
            assert!(!launches[1].iter().any(|arg| arg == "--desktop-of"));
            // If the replacement exits, only the locker remains.
            state.display_handle.backend_handle().kill_client(state.lock.over.clone().unwrap(), DisconnectReason::ConnectionClosed);
            state.saver_tick();
            assert!(state.lock.locked() && state.lock.over.is_none() && !state.saver.running());
        });
    }

    /// The screen saver's picture of the desktop leaves nothing on disk
    /// once withdrawn (the screen locked as its save was under way): no
    /// picture and no `NAME.part`, not even for a moment. A save that
    /// fails to rename removes its `NAME.part` too.
    #[test]
    fn a_withdrawn_picture_leaves_no_file() {
        use crate::test_panels::{HANG_GUARD, Rig, isolated, ready};
        use rustix::{fs::inotify::{self, ReadFlags}, io::Errno};
        isolated("screenshot::tests::a_withdrawn_picture_leaves_no_file", || {
            let mut rig = Rig::start();
            let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("shots");
            std::fs::create_dir(&dir).unwrap();
            let (path, part) = (dir.join("desktop.png"), dir.join("desktop.png.part"));
            // Force the first attempted rename to fail.
            std::fs::create_dir(&path).unwrap();
            let watch = inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK).unwrap();
            inotify::add_watch(&watch, &dir, inotify::WatchFlags::CREATE | inotify::WatchFlags::MOVED_TO).unwrap();
            // Each save answers its requester once it is done.
            let (conn, peer) = crate::ipc::Conn::test_pair();
            let mut answers = std::io::BufReader::new(peer);
            let start = |rig: &mut Rig, withdrawn: &Withdrawn| {
                let shot = Shot { conn: Some(conn.clone()), withdrawn: Some(withdrawn.clone()), ..Shot::screen(path.clone()) };
                save_taken(&mut rig.state.ipc, shot, Ok(image::RgbaImage::new(4, 4)), 1.5, None, false);
            };
            let mut answer = |rig: &mut Rig| -> Reply {
                let deadline = Instant::now() + HANG_GUARD;
                while !ready(answers.get_ref().as_raw_fd(), 0) {
                    assert!(Instant::now() < deadline, "hit the hang guard waiting for the save to end");
                    rig.step();
                }
                let mut line = String::new();
                answers.read_line(&mut line).unwrap();
                serde_json::from_str(&line).unwrap()
            };
            // Withdrawn while its save is under way: the lock held as
            // `withdraw` holds it, so the save can't get past it first.
            let withdrawn = Withdrawn::default();
            let mut gone = withdrawn.lock().unwrap();
            start(&mut rig, &withdrawn);
            gone.withdrawn = true;
            drop(gone);
            assert_eq!(answer(&mut rig), Reply::Error { message: WITHDRAWN.into() });
            let creations = || {
                let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
                let mut events = inotify::Reader::new(&watch, &mut buf);
                let mut names = Vec::new();
                loop {
                    match events.next() {
                        Ok(e) => names.push((e.events(), e.file_name().expect("unexpected nameless event or overflow").to_str().unwrap().to_owned())),
                        Err(Errno::INTR) => continue,
                        Err(Errno::AGAIN) => return names,
                        Err(e) => panic!("reading picture events: {e}"),
                    }
                }
            };
            assert!(creations().is_empty(), "a withdrawn picture was written");
            let staged = (ReadFlags::CREATE, "desktop.png.part".to_owned());
            start(&mut rig, &Withdrawn::default());
            assert!(matches!(answer(&mut rig), Reply::Error { .. }));
            assert_eq!(creations(), std::slice::from_ref(&staged));
            assert!(!part.exists(), "a failed rename left its .part");
            std::fs::remove_dir(&path).unwrap();

            let result = publish(&part, &path, &Withdrawn::default(), |file| {
                file.write_all(b"incomplete")?;
                Err(std::io::Error::other("short write"))
            });
            assert_eq!(result.unwrap_err(), "short write");
            assert_eq!(creations(), std::slice::from_ref(&staged));
            assert!(!part.exists() && !path.exists());

            let shot = Withdrawn::default();
            start(&mut rig, &shot);
            assert_eq!(answer(&mut rig), Reply::Ok);
            assert_eq!(creations(), [staged, (ReadFlags::MOVED_TO, "desktop.png".to_owned())]);
            assert_eq!(image::image_dimensions(&path).unwrap(), (4, 4));
            assert_eq!(olo_xdg::png_size(std::io::Cursor::new(std::fs::read(&path).unwrap())).unwrap().per_metre, Some((5669, 5669)));
            withdraw(&shot, &path);
            assert!(!part.exists() && !path.exists());
            assert!(creations().is_empty());
        });
    }
}

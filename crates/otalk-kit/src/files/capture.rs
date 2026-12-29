//! The native Save panel approves one capture. The VM receives a name
//! and a key for drawing the latest preview in this window.

use std::{
    fs::{File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering, mpsc::RecvTimeoutError},
    time::{Duration, Instant},
};

use image::{ImageEncoder, RgbaImage, codecs::png::PngEncoder};
use olo_kit::{
    RenderImage,
    file_panel::{FilePanel, PanelResult, Verdict},
    files::{
        Identity,
        entry::{Entry, Held, System},
    },
};
use olo_protocol::{Client, ImageFormat, Reply, Request, WindowInfo};
use serde::Serialize;

use super::{Cancellation, Choices, activity::Prompt};

const PANEL: &str = "Save screenshot as…";
const COUNTDOWN: &str = "Screenshot countdown";
const UNAVAILABLE: &str = "Couldn’t take the screenshot.";
const FILE_ERROR: &str = "Couldn’t save the screenshot. Check the destination before trying again.";
const MAX_PIXELS: u64 = 24 * 1024 * 1024;
const PREVIEW_EDGE: u32 = 960;

#[derive(Default)]
pub(crate) struct Preview {
    last: Option<(String, Arc<RenderImage>)>,
}

impl Preview {
    pub(crate) fn preview(&self, token: &str) -> Option<Arc<RenderImage>> {
        self.last.as_ref().filter(|(key, _)| key == token).map(|(_, image)| image.clone())
    }
}

#[derive(Default, Serialize)]
struct Capture {
    saved: bool,
    name: String,
    token: String,
    width: u32,
    height: u32,
    error: &'static str,
    cancelled: bool,
}

#[derive(Debug)]
enum Failure {
    Cancelled,
    Problem(&'static str),
}

impl From<&'static str> for Failure {
    fn from(message: &'static str) -> Self {
        Self::Problem(message)
    }
}

type ResultOf<T> = Result<T, Failure>;

fn running(cancel: &Cancellation) -> ResultOf<()> {
    if cancel.stop.load(Ordering::Acquire) { Err(Failure::Cancelled) } else { Ok(()) }
}

pub(super) fn take(choices: &mut Choices, window: bool, border: bool, pointer: bool, delay: i64) -> Result<String, String> {
    let result = match run(choices, window, border, pointer, delay) {
        Ok(saved) => saved,
        Err(Failure::Cancelled) => Capture { cancelled: true, ..Default::default() },
        Err(Failure::Problem(error)) => Capture { error, ..Default::default() },
    };
    serde_json::to_string(&result).map_err(|e| e.to_string())
}

fn run(choices: &Choices, window: bool, border: bool, pointer: bool, delay: i64) -> ResultOf<Capture> {
    let cancel = &choices.cancel;
    running(cancel)?;
    if choices.private {
        return Err("Screenshots are unavailable in a private window.".into());
    }
    if !(0..=30).contains(&delay) {
        return Err("Choose a delay from 0 to 30 seconds.".into());
    }
    let subject = if window { "the active window" } else { "the screen under the pointer" };
    let when = match delay {
        0 => String::new(),
        1 => " after 1 second".into(),
        n => format!(" after {n} seconds"),
    };
    let panel = FilePanel::save(PathBuf::new(), "Screenshot.png")
        .message(format!("Save will capture {subject}{when}. The otalk app “{}” will show a preview.", choices.app))
        .check(|path, _| if png(path) { Verdict::Go } else { Verdict::Refuse("Choose a name ending in .png.".into()) });
    let answer = choices.choose(PANEL, panel).map_err(|_| "The Save panel closed.");
    running(cancel)?;
    let answer = answer?;
    let PanelResult::Chosen(path) = answer.result else { return Err(Failure::Cancelled) };
    let target = Destination::approved(&path, answer.replacing)?;
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|_| UNAVAILABLE)?;
    let token = format!("{:032x}", u128::from_ne_bytes(random));
    countdown(cancel, delay as u64)?;
    let image = picture(cancel, window, border, pointer)?;
    running(cancel)?;
    let (width, height) = image.dimensions();
    let preview = thumbnail(&image);
    target.save(&image, cancel)?;
    let mut cache = choices.capture.lock().unwrap_or_else(|e| e.into_inner());
    choices.used_desktop.store(true, Ordering::Release);
    cache.last = Some((token.clone(), preview));
    Ok(Capture { saved: true, token, name: target.name, width, height, ..Default::default() })
}

fn countdown(cancel: &Cancellation, seconds: u64) -> ResultOf<()> {
    running(cancel)?;
    if seconds == 0 {
        return Ok(());
    }
    let message = |left| if left == 1 { "Taking the screenshot in 1 second.".to_owned() } else { format!("Taking the screenshot in {left} seconds.") };
    let prompt = Prompt::open(cancel, COUNTDOWN, "screenshot", &message(seconds), &["Take Now", "Cancel"], None)?;
    let end = Instant::now() + Duration::from_secs(seconds);
    for left in (1..=seconds).rev() {
        running(cancel)?;
        if left != seconds {
            let text = message(left);
            prompt.handle.update(move |alert, cx| alert.set_message(text, cx));
        }
        let next = end - Duration::from_secs(left - 1);
        match prompt.reply.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(Some(0)) => break,
            Err(RecvTimeoutError::Timeout) => {}
            _ => return Err(Failure::Cancelled),
        }
    }
    running(cancel)
}

fn windows(client: &mut Client) -> ResultOf<Vec<WindowInfo>> {
    match client.request(&Request::ListWindows) {
        Ok(Reply::Windows { windows }) => {
            let me = std::process::id() as i32;
            if windows.iter().any(|w| w.pid == Some(me) && !w.minimized && matches!(w.title.as_str(), PANEL | COUNTDOWN)) {
                return Err("Wait for the screenshot panel to close and try again.".into());
            }
            Ok(windows)
        }
        _ => Err(UNAVAILABLE.into()),
    }
}

fn mine(w: &WindowInfo, surface: u32) -> bool {
    surface != 0 && w.surface == Some(surface) && w.pid == Some(std::process::id() as i32)
}

fn active(windows: &[WindowInfo]) -> ResultOf<u64> {
    let mut focused = windows.iter().filter(|w| w.focused && !w.minimized);
    match (focused.next(), focused.next()) {
        (Some(w), None) if w.pid != Some(std::process::id() as i32) => Ok(w.id),
        _ => Err("Set a delay and focus the window you want to capture.".into()),
    }
}

fn picture(cancel: &Cancellation, window: bool, border: bool, pointer: bool) -> ResultOf<RgbaImage> {
    // The panel and countdown close on their own loopers. Let the next
    // frame arrive and check that both are gone before taking a picture.
    std::thread::sleep(Duration::from_millis(250));
    running(cancel)?;
    let dir = tempfile::Builder::new().prefix("otalk-shot-").permissions(Permissions::from_mode(0o700)).tempdir_in(olo_protocol::runtime_dir()).map_err(|_| UNAVAILABLE)?;
    let path = dir.path().join("picture.rgba");
    let mut client = Client::connect_until(Instant::now() + Duration::from_secs(5)).map_err(|_| UNAVAILABLE)?;
    {
        let mut server = cancel.server.lock().map_err(|_| UNAVAILABLE)?;
        running(cancel)?;
        if server.is_some() {
            return Err("A screenshot is already in progress.".into());
        }
        *server = Some(client.closer().map_err(|_| UNAVAILABLE)?);
    }
    let result = request(&mut client, cancel, window, border, pointer, &path);
    cancel.server.lock().unwrap_or_else(|e| e.into_inner()).take();
    running(cancel)?;
    result?;
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(|_| UNAVAILABLE)?;
    read_pixels(file, cancel)
}

fn request(client: &mut Client, cancel: &Cancellation, window: bool, border: bool, pointer: bool, path: &Path) -> ResultOf<()> {
    let surface = cancel.surface.load(Ordering::Acquire);
    let before = windows(client)?;
    // If the person switched to another window during the countdown,
    // leave it in front. Never hide a sibling window of the same app.
    let hide = before.iter().find(|w| w.focused && !w.minimized && mine(w, surface)).map(|w| w.id);
    running(cancel)?;
    let result = (|| {
        let ready = if let Some(id) = hide {
            if !matches!(client.request(&Request::Minimize { id }), Ok(Reply::Ok)) {
                return Err(UNAVAILABLE.into());
            }
            std::thread::sleep(Duration::from_millis(250));
            running(cancel)?;
            let ready = windows(client)?;
            if !ready.iter().any(|w| w.id == id && w.minimized && mine(w, surface)) {
                return Err(UNAVAILABLE.into());
            }
            ready
        } else {
            before
        };
        let window = if window { Some(active(&ready)?) } else { None };
        let path = path.to_str().ok_or(UNAVAILABLE)?.to_owned();
        running(cancel)?;
        let shot = Request::Screenshot { path, output: None, window, border, pointer, format: ImageFormat::Rgba, as_shown: false };
        if matches!(client.request(&shot), Ok(Reply::Ok)) { Ok(()) } else { Err(UNAVAILABLE.into()) }
    })();
    if let Some(id) = hide
        && let Ok(mut restore) = Client::connect_until(Instant::now() + Duration::from_secs(1))
        && windows(&mut restore).is_ok_and(|list| list.iter().any(|w| w.id == id && w.minimized && mine(w, surface)))
    {
        let _ = restore.request(&Request::Activate { id });
    }
    result
}

fn read_pixels(mut file: File, cancel: &Cancellation) -> ResultOf<RgbaImage> {
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    let mut header = [0; 8];
    file.read_exact(&mut header).map_err(|_| UNAVAILABLE)?;
    let width = u32::from_le_bytes(header[..4].try_into().unwrap());
    let height = u32::from_le_bytes(header[4..].try_into().unwrap());
    let pixels = u64::from(width) * u64::from(height);
    if !meta.is_file() || pixels == 0 || pixels > MAX_PIXELS || width.max(height) > 16384 || meta.len() != 8 + pixels * 4 {
        return Err("The screenshot is incomplete or too large.".into());
    }
    let mut bytes = vec![0; pixels as usize * 4];
    for chunk in bytes.chunks_mut(256 * 1024) {
        running(cancel)?;
        file.read_exact(chunk).map_err(|_| UNAVAILABLE)?;
    }
    RgbaImage::from_raw(width, height, bytes).ok_or(UNAVAILABLE.into())
}

fn thumbnail(image: &RgbaImage) -> Arc<RenderImage> {
    let edge = image.width().max(image.height());
    let mut small = if edge > PREVIEW_EDGE {
        let fit = |n: u32| ((n * PREVIEW_EDGE + edge / 2) / edge).max(1);
        image::imageops::thumbnail(image, fit(image.width()), fit(image.height()))
    } else {
        image.clone()
    };
    // Olo draws straight BGRA. The original stays RGBA for the PNG.
    for pixel in small.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Arc::new(RenderImage::new([image::Frame::new(small)]))
}

fn png(path: &Path) -> bool {
    path.extension().is_some_and(|s| s.eq_ignore_ascii_case("png"))
}

struct Destination {
    entry: Entry,
    replacing: Option<Identity>,
    name: String,
}

impl Destination {
    fn approved(path: &Path, replacing: Option<Identity>) -> ResultOf<Self> {
        if !png(path) {
            return Err("Choose a name ending in .png.".into());
        }
        let name = path.file_name().ok_or(FILE_ERROR)?;
        let entry = Entry::leaf(path.parent().ok_or(FILE_ERROR)?, name).map_err(|_| FILE_ERROR)?;
        match (entry.look(), replacing) {
            (Ok(Held::Nothing), None) => {}
            (Ok(Held::File(found)), Some(approved)) if found == approved => {}
            _ => return Err(FILE_ERROR.into()),
        }
        let name = name.to_string_lossy().replace(char::is_control, " ");
        Ok(Self { entry, replacing, name })
    }

    fn save(&self, image: &RgbaImage, cancel: &Cancellation) -> ResultOf<()> {
        running(cancel)?;
        let mut draft = self.entry.draft(0o600).map_err(|_| FILE_ERROR)?;
        let writer = Writer { file: draft.file(), cancel };
        let result = PngEncoder::new(writer).write_image(image.as_raw(), image.width(), image.height(), image::ExtendedColorType::Rgba8);
        running(cancel)?;
        result.map_err(|_| FILE_ERROR)?;
        draft.seal(None).map_err(|_| FILE_ERROR)?;
        running(cancel)?;
        match self.replacing {
            Some(id) => self.entry.replace(draft, &id, &System),
            None => self.entry.put_new(draft, &System),
        }
        .map_err(|_| FILE_ERROR)?;
        Ok(())
    }
}

struct Writer<'a> {
    file: &'a File,
    cancel: &'a Cancellation,
}

impl Write for Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancel.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("Screenshot cancelled."));
        }
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn frame(w: u32, h: u32, bytes: &[u8]) -> File {
        use std::io::Seek as _;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&w.to_le_bytes()).unwrap();
        file.write_all(&h.to_le_bytes()).unwrap();
        file.write_all(bytes).unwrap();
        file.rewind().unwrap();
        file
    }

    #[test]
    fn the_owner_requires_both_ids_and_window_capture_needs_a_focus() {
        let me = std::process::id() as i32;
        let mut w: WindowInfo = serde_json::from_value(serde_json::json!({
            "id": 6, "surface": 19, "app_id": "test", "title": "Capture", "pid": me,
            "workspace": 0, "minimized": false, "focused": true
        }))
        .unwrap();
        assert!(mine(&w, 19));
        assert!(!mine(&w, 0));
        assert!(!mine(&w, 18));
        assert!(active(std::slice::from_ref(&w)).is_err());
        w.pid = Some(me ^ 1);
        assert!(!mine(&w, 19));
        assert_eq!(active(std::slice::from_ref(&w)).unwrap(), 6);
        assert!(active(&[w.clone(), w.clone()]).is_err());
        w.minimized = true;
        assert!(active(&[w]).is_err());
        assert!(active(&[]).is_err());
    }

    #[test]
    fn only_complete_bounded_frames_reach_the_preview() {
        let cancel = Cancellation::default();
        for (w, h) in [(0, 0), (u32::MAX, u32::MAX), (16385, 1), (8192, 8192), (1, 1), (4, 1)] {
            assert!(read_pixels(frame(w, h, &[0; 8]), &cancel).is_err());
        }
        let shot = read_pixels(frame(2, 1, &[1, 2, 3, 255, 5, 6, 7, 128]), &cancel).unwrap();
        let mut cache = Preview { last: Some(("first".into(), thumbnail(&shot))) };
        assert!(cache.preview("").is_none());
        let first = cache.preview("first").unwrap();
        assert_eq!(first.as_bytes(0).unwrap(), &[3, 2, 1, 255, 7, 6, 5, 128]);
        let wide = thumbnail(&RgbaImage::new(PREVIEW_EDGE * 2, 10));
        assert_eq!(wide.as_bytes(0).unwrap().len(), PREVIEW_EDGE as usize * 5 * 4);
        cache.last = Some(("second".into(), wide));
        assert!(cache.preview("first").is_none());
        assert!(cache.preview("second").is_some());
    }

    #[test]
    fn one_save_uses_only_the_approved_entry_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Example.PNG");
        let cancel = Cancellation::default();
        let image = RgbaImage::from_pixel(2, 1, image::Rgba([9, 7, 3, 255]));
        let fresh = Destination::approved(&path, None).unwrap();
        assert_eq!(fresh.name, "Example.PNG");
        fresh.save(&image, &cancel).unwrap();
        let png = fs::read(&path).unwrap();
        assert_eq!(image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap().into_rgba8(), image);
        assert!(Destination::approved(&path, None).is_err());
        let replace = Destination::approved(&path, Identity::at(&path).unwrap()).unwrap();
        fs::write(&path, "changed by another editor").unwrap();
        assert!(replace.save(&image, &cancel).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"changed by another editor");
        let link = dir.path().join("link.png");
        symlink(&path, &link).unwrap();
        assert!(Destination::approved(&link, Identity::at(&path).unwrap()).is_err());
        assert!(Destination::approved(&dir.path().join("other.txt"), None).is_err());
        let target = Destination::approved(&path, Identity::at(&path).unwrap()).unwrap();
        target.save(&image, &cancel).unwrap();
        assert_eq!(fs::read(&path).unwrap(), png);
    }

    #[test]
    fn cancellation_and_invalid_options_do_not_open_a_panel_or_write() {
        let mut choices = Choices::new(Cancellation::default());
        for delay in [-1, 31] {
            let reply: serde_json::Value = serde_json::from_str(&take(&mut choices, false, true, false, delay).unwrap()).unwrap();
            assert_eq!(reply["saved"], false);
            assert!(!reply["error"].as_str().unwrap().is_empty());
        }
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Example.png");
        let target = Destination::approved(&path, None).unwrap();
        choices.cancel.cancel();
        assert!(matches!(target.save(&RgbaImage::new(1, 1), &choices.cancel), Err(Failure::Cancelled)));
        assert!(matches!(countdown(&choices.cancel, 30), Err(Failure::Cancelled)));
        assert!(!path.exists());
        let reply: serde_json::Value = serde_json::from_str(&take(&mut choices, true, true, true, 30).unwrap()).unwrap();
        assert_eq!(reply, serde_json::json!({"saved":false, "token":"", "name":"", "error":"", "width":0, "height":0, "cancelled":true}));
    }
}

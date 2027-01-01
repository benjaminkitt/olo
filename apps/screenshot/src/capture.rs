//! The work, all on worker threads: asking app_server for the picture
//! (hiding our own window while it is taken), and writing it out.

use std::{
    fs::{File, Permissions},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use olo_protocol::{Client, Reply, Request, WindowInfo, notifications::FileId};
use serde::{Deserialize, Serialize};

use crate::recording::{Place, SaveWords, Unfinished};

/// What to take; Screenshot's settings are these plus where to save.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub window: bool,
    pub border: bool,
    pub pointer: bool,
    pub delay: u32,
    pub format: Format,
    pub folder: Option<PathBuf>,
    /// The window to take (`--window ID`), rather than the active one:
    /// from the command palette, which is itself active by then.
    #[serde(skip)]
    pub window_id: Option<olo_protocol::WindowId>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { window: false, border: true, pointer: false, delay: 0, format: Format::Png, folder: None, window_id: None }
    }
}

fn settings_path() -> PathBuf {
    olo_xdg::config_dir().join("screenshot.json")
}

impl Settings {
    pub fn load() -> Settings {
        olo_kit::store::load(&settings_path()).unwrap_or_default()
    }

    /// Off the UI thread.
    pub fn store(&self) {
        olo_kit::store::save(settings_path(), self);
    }

    /// Where pictures go: the chosen folder, else Pictures, else home.
    pub fn folder(&self) -> PathBuf {
        self.folder.clone().filter(|f| f.is_dir()).unwrap_or_else(default_folder)
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

pub fn default_folder() -> PathBuf {
    olo_xdg::user_dir("PICTURES").unwrap_or_else(home)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    Png,
    Jpeg,
    Bmp,
    Tiff,
    WebP,
}

impl Format {
    pub const ALL: [Format; 5] = [Format::Png, Format::Jpeg, Format::Bmp, Format::Tiff, Format::WebP];

    pub fn label(self) -> &'static str {
        match self {
            Format::Png => "PNG image",
            Format::Jpeg => "JPEG image",
            Format::Bmp => "BMP image",
            Format::Tiff => "TIFF image",
            Format::WebP => "WebP image",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpeg => "jpg",
            Format::Bmp => "bmp",
            Format::Tiff => "tiff",
            Format::WebP => "webp",
        }
    }

    /// The format a file's name says (`shot.jpg`, `SHOT.PNG`), if it's one
    /// of these.
    pub fn of_name(path: &Path) -> Option<Format> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => Some(Format::Png),
            "jpg" | "jpeg" => Some(Format::Jpeg),
            "bmp" => Some(Format::Bmp),
            "tif" | "tiff" => Some(Format::Tiff),
            "webp" => Some(Format::WebP),
            _ => None,
        }
    }

    fn image_format(self) -> image::ImageFormat {
        match self {
            Format::Png => image::ImageFormat::Png,
            Format::Jpeg => image::ImageFormat::Jpeg,
            Format::Bmp => image::ImageFormat::Bmp,
            Format::Tiff => image::ImageFormat::Tiff,
            Format::WebP => image::ImageFormat::WebP,
        }
    }
}

/// A picture taken: the PNG app_server wrote, and its pixels.
#[derive(Clone)]
pub struct Shot {
    pub png: PathBuf,
    pub image: Arc<image::RgbaImage>,
}

/// Where app_server writes our pictures (one per process; replaced by the
/// next).
pub fn scratch_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    dir.join(format!("olo-screenshot-{}.png", std::process::id()))
}

/// Removes pictures left by Screenshots that ended without tidying up
/// (killed): the runtime directory is memory. One whose process is still
/// running (another Screenshot's) stays; a reload keeps its pid, and its
/// own.
pub fn sweep() {
    sweep_in(&std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from));
}

fn sweep_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix("olo-screenshot-")).and_then(|n| n.split('.').next()).and_then(|p| p.parse::<u32>().ok()) else { continue };
        let ours = std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe.file_name().is_some_and(|n| n.to_string_lossy().starts_with("olo-screenshot")));
        if !ours {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn request(client: &mut Client, req: &Request) -> Result<Reply, String> {
    match client.request(req).map_err(|e| e.to_string())? {
        Reply::Error { message } => Err(message),
        reply => Ok(reply),
    }
}

pub(super) fn windows(client: &mut Client) -> Result<Vec<WindowInfo>, String> {
    match request(client, &Request::ListWindows)? {
        Reply::Windows { windows } => Ok(windows),
        _ => Err("unexpected reply".into()),
    }
}

/// Take a screenshot as `settings` say. With `hide`, our own windows are
/// minimized first (and brought back after), so they aren't in it and
/// the active window is the one behind them.
pub fn take(settings: &Settings, hide: bool) -> Result<Shot, String> {
    let mut client = Client::connect().map_err(|e| e.to_string())?;
    let me = std::process::id() as i32;
    let mine: Vec<u64> = if hide { windows(&mut client)?.iter().filter(|w| w.pid == Some(me) && !w.minimized).map(|w| w.id).collect() } else { Vec::new() };
    for &id in &mine {
        request(&mut client, &Request::Minimize { id })?;
    }
    if !mine.is_empty() {
        // Long enough for the next frame to be drawn without them.
        std::thread::sleep(Duration::from_millis(250));
    }
    if settings.delay > 0 {
        std::thread::sleep(Duration::from_secs(settings.delay.min(60) as u64));
    }
    let result = (|| {
        let window = if let Some(id) = settings.window_id {
            Some(id)
        } else if settings.window {
            // The active window, or the whole screen if there is none.
            windows(&mut client)?.into_iter().find(|w| w.focused && !w.minimized && w.pid != Some(me)).map(|w| w.id)
        } else {
            None
        };
        let png = scratch_path();
        // Keep banners hidden after the delay through the compositor reply.
        let hold = crate::saved::put_away();
        request_image(&mut client, settings, window, &png)?;
        drop(hold);
        let image = image::open(&png).map_err(|e| e.to_string())?.into_rgba8();
        Ok(Shot { png, image: Arc::new(image) })
    })();
    for &id in &mine {
        let _ = request(&mut client, &Request::Activate { id });
    }
    result
}

pub(super) fn request_image(client: &mut Client, settings: &Settings, window: Option<u64>, png: &Path) -> Result<(), String> {
    request(client, &Request::Screenshot { path: png.display().to_string(), output: None, window, border: settings.border, pointer: settings.pointer, format: Default::default(), as_shown: false })?;
    Ok(())
}

/// A recording started from Screenshot's window: our windows minimized
/// first (so they aren't in it, and the active window is the one behind
/// them, as for `take`), then the active window, if there is one.
pub fn step_aside() -> Result<Option<u64>, String> {
    let mut client = Client::connect().map_err(|e| e.to_string())?;
    let me = std::process::id() as i32;
    let mine: Vec<u64> = windows(&mut client)?.iter().filter(|w| w.pid == Some(me) && !w.minimized).map(|w| w.id).collect();
    for &id in &mine {
        request(&mut client, &Request::Minimize { id })?;
    }
    if !mine.is_empty() {
        // Long enough for the next frame to be drawn without them.
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(windows(&mut client)?.into_iter().find(|w| w.focused && !w.minimized && w.pid != Some(me)).map(|w| w.id))
}

/// One output's picture, as it is (no pointer), for the region picker.
pub fn take_output(output: Option<String>) -> Result<image::RgbaImage, String> {
    let mut client = Client::connect().map_err(|e| e.to_string())?;
    let png = scratch_path().with_extension(format!("{}.png", output.as_deref().unwrap_or("screen")));
    request(&mut client, &Request::Screenshot { path: png.display().to_string(), output, window: None, border: true, pointer: false, format: Default::default(), as_shown: false })?;
    let image = image::open(&png).map_err(|e| e.to_string())?.into_rgba8();
    let _ = std::fs::remove_file(&png);
    Ok(image)
}

/// `screenshotN`, the first N not taken in `folder` in any format.
pub fn next_name(folder: &Path) -> String {
    next_name_from(folder, 1).1
}

/// The first free name from number `from` on, and its number. Taken is
/// anything there by that name, a link to nothing too (`symlink_metadata`:
/// `exists` said a dangling link's name was free, and its every save, a
/// thousand tries at that one name, failed).
fn next_name_from(folder: &Path, from: u32) -> (u32, String) {
    (from..)
        .map(|n| (n, format!("screenshot{n}")))
        .find(|(_, stem)| !Format::ALL.iter().any(|f| std::fs::symlink_metadata(folder.join(format!("{stem}.{}", f.extension()))).is_ok()))
        .unwrap_or((from, "screenshot".into()))
}

/// The name with `format`'s extension (replacing any image extension).
pub fn file_name(name: &str, format: Format) -> String {
    let name = name.trim();
    let stem = Format::ALL
        .iter()
        .find_map(|f| {
            let ext = format!(".{}", f.extension());
            // (Where its end begins on a letter's edge: "café123" has none
            // four bytes from its end, and cutting there ended the window.)
            name.len().checked_sub(ext.len()).filter(|&i| name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(&ext)).map(|i| &name[..i])
        })
        .or_else(|| name.strip_suffix(".jpeg"))
        .unwrap_or(name);
    format!("{stem}.{}", format.extension())
}

pub(super) fn encode<R: std::io::Read>(image: &image::RgbaImage, png: impl FnOnce() -> std::io::Result<R>, format: Format, file: &std::fs::File) -> image::ImageResult<()> {
    use std::io::Write as _;
    let mut w = std::io::BufWriter::new(file);
    match format {
        // Already encoded.
        Format::Png => {
            let mut png = png()?;
            std::io::copy(&mut png, &mut w)?;
        }
        // No alpha: flatten onto white.
        Format::Jpeg => {
            let mut rgb = image::RgbImage::new(image.width(), image.height());
            for (d, s) in rgb.pixels_mut().zip(image.pixels()) {
                let a = s.0[3] as u32;
                *d = image::Rgb(std::array::from_fn(|k| ((s.0[k] as u32 * a + 255 * (255 - a)) / 255) as u8));
            }
            rgb.write_to(&mut w, format.image_format())?;
        }
        _ => image.write_to(&mut w, format.image_format())?,
    }
    w.flush()?;

    Ok(())
}

/// `shot` written as `format` into a file of this save's own in the folder
/// that `place` is in (made new, never one that's there: two shortcuts at
/// once each write their own), whole and synced. It has the permissions of
/// the file that it is to replace, given to it by `set`: where that can't be
/// done, it is an error, and the other file stays as it is.
fn write_part(shot: &Shot, place: &Place, format: Format, set: impl Fn(&File, Permissions) -> std::io::Result<()>) -> Result<Unfinished, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let (part, file) = place.part()?;
    encode(&shot.image, || File::open(&shot.png), format, &file).map_err(|e| place.encode_error(e))?;
    if let Some(mode) = place.mode_to_keep(&part)? {
        set(&file, Permissions::from_mode(mode)).map_err(|e| place.write_error(e))?;
    }
    file.sync_all().map_err(|e| place.write_error(e))?;
    Ok(part)
}

fn not_seen(words: SaveWords, path: &Path) -> String {
    match words {
        SaveWords::Command => format!("{}: the file written couldn't be looked at", path.display()),
        SaveWords::Window => olo_kit::words::tr("Screenshot can’t find the original file. It may have moved or changed.").to_owned(),
    }
}

/// Write `shot` to `path` as `format` (an explicit Save: a name the
/// person gave, put over a file of that name, whose permissions it
/// keeps), whole or not at all. Where it went (its folder may have been
/// renamed meanwhile), and the file as it was written (whatever has its
/// name since): what its notification's actions act on, and nothing else,
/// ever.
pub fn save(shot: &Shot, path: &Path, format: Format) -> Result<(PathBuf, FileId), String> {
    save_with(shot, path, format, SaveWords::Command, File::set_permissions)
}

/// [`save`], `set` giving the file its permissions.
fn save_with(shot: &Shot, path: &Path, format: Format, words: SaveWords, set: impl Fn(&File, Permissions) -> std::io::Result<()>) -> Result<(PathBuf, FileId), String> {
    let place = Place::with_words(path, true, words)?;
    let (to, id) = place.put(&mut write_part(shot, &place, format, set)?)?;
    let id = id.ok_or_else(|| not_seen(words, &to))?;
    Ok((to, id))
}

/// Write `shot` as `format` under the first free name in `folder` (a
/// shortcut's: "screenshot4.png"), whole or not at all, and never over a
/// file: another save taking that name meanwhile, the next. Where it
/// went, and the file as written.
pub fn save_new(shot: &Shot, folder: &Path, format: Format) -> Result<(PathBuf, FileId), String> {
    save_new_with(shot, folder, format, SaveWords::Command)
}

/// A typed name may replace a file. Another save can take a suggestion
/// before the window's worker has written the picture.
pub fn save_from_window(shot: &Shot, folder: &Path, typed: Option<&str>, format: Format) -> Result<(PathBuf, FileId), String> {
    match typed {
        Some(name) => save_with(shot, &folder.join(file_name(name, format)), format, SaveWords::Window, File::set_permissions),
        None => save_new_with(shot, folder, format, SaveWords::Window),
    }
}

fn save_new_with(shot: &Shot, folder: &Path, format: Format, words: SaveWords) -> Result<(PathBuf, FileId), String> {
    // (Which name, once it's written.)
    let place = Place::with_words(&folder.join(file_name("screenshot", format)), false, words)?;
    let mut part = write_part(shot, &place, format, File::set_permissions)?;
    let mut from = 1;
    for _ in 0..1000 {
        let (n, stem) = next_name_from(folder, from);
        let name = file_name(&stem, format);
        match part.put_at(name.as_ref(), libc::RENAME_NOREPLACE) {
            Ok(id) => {
                let path = place.folder_now().unwrap_or_else(|_| folder.to_owned()).join(name);
                return id.map(|id| (path.clone(), id)).ok_or_else(|| not_seen(words, &path));
            }
            // (Taken meanwhile: the next number on, never that one again.)
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => from = n + 1,
            Err(e) => return Err(words.placing(&folder.join(name), &e)),
        }
    }
    Err(words.no_name(&folder.join("screenshot"), || format!("{}: no free name", folder.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shortcut's save takes the first free name and never a file's that's there; each writes a file of its
    /// own first (two at once each keep their own picture), and what's said of it is the file as written. An
    /// explicit Save is put over a file of its name.
    #[test]
    fn a_shortcuts_save_never_takes_a_files_place() {
        let folder = crate::test_dir::new("olo-shot-save-test-");
        let dir = folder.path();
        let png = dir.join("taken.png");
        let image = image::RgbaImage::from_pixel(4, 3, image::Rgba([9, 8, 7, 255]));
        image.save(&png).unwrap();
        let shot = Shot { png: png.clone(), image: Arc::new(image) };
        std::fs::write(dir.join("screenshot1.png"), b"someone's").unwrap();
        let (a, ida) = save_new(&shot, dir, Format::Png).unwrap();
        let (b, idb) = save_new(&shot, dir, Format::Png).unwrap();
        assert_eq!((a.file_name().unwrap().to_str(), b.file_name().unwrap().to_str()), (Some("screenshot2.png"), Some("screenshot3.png")));
        assert_ne!(ida, idb);
        assert_eq!((FileId::of(&a), FileId::of(&b)), (Some(ida), Some(idb)));
        assert_eq!(std::fs::read(dir.join("screenshot1.png")).unwrap(), b"someone's");
        assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&png).unwrap());
        // A link to nothing by the next name is a taken name: passed over, the save going to the one after
        // (taken for free, a thousand tries at it failed, and the picture was lost).
        std::os::unix::fs::symlink(dir.join("nowhere.png"), dir.join("screenshot4.png")).unwrap();
        let (c, _) = save_new(&shot, dir, Format::Png).unwrap();
        assert_eq!(c.file_name().unwrap().to_str(), Some("screenshot5.png"));
        assert!(std::fs::symlink_metadata(dir.join("screenshot4.png")).unwrap().file_type().is_symlink());
        // (Each wrote its own file first, and none is left.)
        assert!(!std::fs::read_dir(dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".part")));
        // An explicit Save: over the file of its name, said as written.
        let (to, id) = save(&shot, &dir.join("screenshot1.png"), Format::Jpeg).unwrap();
        assert_eq!((&to, FileId::of(&to)), (&dir.join("screenshot1.png"), Some(id)));
        assert_ne!(std::fs::read(&to).unwrap(), b"someone's");
    }

    /// On a file system that won't have the file's permissions set, a picture can't be made as private as the
    /// one it is to replace. That one stays, and nothing is left beside it.
    #[test]
    fn a_picture_that_cant_be_as_private_replaces_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("olo-shot-mode-test-");
        let earlier = folder.path().join("shot.png");
        std::fs::write(&earlier, b"someone's").unwrap();
        std::fs::set_permissions(&earlier, Permissions::from_mode(0o400)).unwrap();
        let shot = Shot { png: "/dev/null".into(), image: Arc::new(image::RgbaImage::new(4, 3)) };
        let saved = save_with(&shot, &earlier, Format::Jpeg, SaveWords::Command, |_, _| Err(std::io::ErrorKind::PermissionDenied.into()));
        assert!(saved.is_err(), "{saved:?}");
        assert_eq!((std::fs::read(&earlier).unwrap(), std::fs::metadata(&earlier).unwrap().permissions().mode() & 0o777), (b"someone's".to_vec(), 0o400));
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1, "nothing else is left");
    }

    #[test]
    fn a_picture_moved_during_save_stays_private() {
        use std::io::Write as _;
        use std::os::unix::{ffi::OsStrExt as _, fs::{OpenOptionsExt as _, PermissionsExt as _}};
        use std::time::Instant;

        let folder = crate::test_dir::new("olo-shot-moved-");
        let dir = folder.path();
        let earlier = dir.join("public.png");
        std::fs::write(&earlier, b"earlier").unwrap();
        std::fs::set_permissions(&earlier, Permissions::from_mode(0o644)).unwrap();
        // Feed the source through a pipe so the move happens during the copy.
        let png = dir.join("source.png");
        let name = std::ffi::CString::new(png.as_os_str().as_bytes()).unwrap();
        // SAFETY: name lives through the call and belongs to this test.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let shot = Shot { png: png.clone(), image: Arc::new(image::RgbaImage::new(4, 3)) };
        let to = earlier.clone();
        let worker = std::thread::spawn(move || save(&shot, &to, Format::Png));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut writer = loop {
            match File::options().write(true).custom_flags(libc::O_NONBLOCK).open(&png) {
                Ok(writer) => break writer,
                Err(e) => assert_eq!(e.raw_os_error(), Some(libc::ENXIO)),
            }
            assert!(!worker.is_finished() && Instant::now() < deadline, "Save never opened the picture");
            std::thread::yield_now();
        };
        let part = std::fs::read_dir(dir).unwrap().flatten().find(|e| e.path().extension().is_some_and(|s| s == "part")).unwrap();
        let moved = dir.join("moved.png");
        std::fs::rename(part.path(), &moved).unwrap();
        writer.write_all(b"private").unwrap();
        drop(writer);
        assert!(worker.join().unwrap().is_err());
        assert_eq!(std::fs::read(earlier).unwrap(), b"earlier");
        assert_eq!(std::fs::read(&moved).unwrap(), b"private");
        assert_eq!(std::fs::metadata(moved).unwrap().permissions().mode() & 0o077, 0);
    }

    /// A name is given its format's ending, whatever letters it is in.
    #[test]
    fn a_name_in_any_letters_gets_its_ending() {
        assert_eq!(file_name("café123", Format::Png), "café123.png");
        assert_eq!(file_name("画像", Format::Jpeg), "画像.jpg");
        assert_eq!(file_name("shot.PNG", Format::WebP), "shot.webp");
        assert_eq!(file_name(" shot.jpeg ", Format::Png), "shot.png");
    }

    #[test]
    fn sweeping_takes_only_dead_screenshots_pictures() {
        let folder = crate::test_dir::new("olo-sweep-test-");
        let dir = folder.path();
        // No process has a pid this high.
        let dead = dir.join("olo-screenshot-4000000000.png");
        let dead_region = dir.join("olo-screenshot-4000000000.HEADLESS-1.png");
        let other = dir.join("olo-restore-1.json");
        for f in [&dead, &dead_region, &other] {
            std::fs::write(f, b"x").unwrap();
        }
        sweep_in(dir);
        assert!(!dead.exists() && !dead_region.exists());
        assert!(other.exists());
    }

    #[test]
    fn names() {
        assert_eq!(file_name("screenshot1", Format::Png), "screenshot1.png");
        assert_eq!(file_name("shot.PNG", Format::Jpeg), "shot.jpg");
        assert_eq!(file_name("shot.jpeg", Format::Png), "shot.png");
        assert_eq!(file_name("my.notes", Format::Bmp), "my.notes.bmp");
        let folder = crate::test_dir::new("olo-shot-test-");
        let dir = folder.path();
        assert_eq!(next_name(dir), "screenshot1");
        std::fs::write(dir.join("screenshot1.jpg"), b"").unwrap();
        assert_eq!(next_name(dir), "screenshot2");
    }

    #[test]
    fn saves_every_format() {
        let folder = crate::test_dir::new("olo-shot-fmt-");
        let dir = folder.path();
        let mut img = image::RgbaImage::new(4, 3);
        img.put_pixel(1, 1, image::Rgba([255, 0, 0, 128]));
        let png = dir.join("src.png");
        img.save(&png).unwrap();
        let shot = Shot { png, image: Arc::new(img) };
        for f in Format::ALL {
            let out = dir.join(file_name("out", f));
            save(&shot, &out, f).unwrap();
            let back = image::open(&out).unwrap();
            assert_eq!((back.width(), back.height()), (4, 3), "{f:?}");
            assert!(!dir.join(format!("out.{}.part", f.extension())).exists());
        }
    }
}

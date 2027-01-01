//! What follows a picture or a recording saved (Ben, 2026-11-28: "when i
//! take a screenshot the thumbnail appears in the bottom left like it's
//! not a proper notification it should have been a notification in the
//! bottom right that uses the existing notification paths and it should
//! support dragging and dropping into the destination"): a notification,
//! through the desktop's notifications (Olo's: apps/notifications), in
//! the screen's lower right with the rest, under Screenshot's name and
//! icon, as Screenshot's choices in Preferences ▸ Notifications and Do
//! Not Disturb have it, and kept in the list. Its picture shown large,
//! whole (a recording's: a moment in, [`poster`]); pressed and dragged
//! out of the notification, the picture is the file (a recording's, its
//! video): to a folder, a chat, a mail. A click opens it; Delete, set
//! apart at the start of its row, and Copy, and in its menu and in the
//! list Show in Tracker too (and a video's Edit).
//!
//! Its actions work for as long as it's in the list, an hour on as well
//! as at once: while this program runs (holding the path it put on the
//! clipboard) they come back to it; once it has gone, the notifications
//! centre starts it again for each (`x-olo-runs`, `olo-screenshot --saved
//! ACTION PATH RECEIPT`). Either way the same ([`act`]), and only on the
//! very file that save made, while it is still that file: its receipt is
//! the file as it was saved ([`FileId`]), kept as one of Screenshot's own
//! as it's saved ([`remember`]). Any program on the bus may send a
//! notification that says it's Screenshot's, and have its buttons start
//! Screenshot with what it likes; and a name is given again (delete a
//! screenshot, take another: it has the first free name), so a name
//! alone is no file's.
//!
//! Never in a picture: whatever is about to take a picture of the screen
//! (a screenshot, the region picker, a recording) has Screenshot's
//! banners put away first, and waits until they're off the screen
//! ([`put_away`]); they stay in the list. Another app's notification is
//! a picture of it, as the person may want.

use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    os::{
        fd::AsRawFd as _,
        unix::fs::{OpenOptionsExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use olo_kit::{
    held_clipboard,
    notify::{Note, NoteEvent, Notifier},
};
use olo_protocol::notifications::FileId;
use olo_xdg::{
    file::rename_new,
    trash::{self, Moved, Receipt},
};
use serde::{Deserialize, Serialize};

use crate::recording::Place;

/// Screenshot's desktop entry: its notifications are its own (its name
/// and icon, its choices in Preferences ▸ Notifications).
pub const ENTRY: &str = "olo-screenshot";
/// How long whatever is about to take a picture waits for Screenshot's
/// banners to go.
const AWAY_WITHIN: Duration = Duration::from_millis(1500);
/// How long a program about to end waits for its notification to have
/// been sent.
const SENT_WITHIN: Duration = Duration::from_secs(3);
/// A recording's picture is made this large at most (pixels on a side):
/// a banner's at 2× and a wide card's in the list.
const POSTER: u32 = 640;
/// Posters of recordings no longer kept go once they're this old (the
/// list keeps a month of what's cleared).
const POSTERS_KEPT: Duration = Duration::from_secs(31 * 24 * 3600);
/// Past this many saved files, drop receipts for files known to have
/// been removed or replaced. Keep them while the drive is unavailable.
const KEPT: usize = 1000;
/// And past this many, the oldest: what's kept stays quick to read.
const KEPT_MOST: usize = 20_000;
/// The most of a picture Copy puts on the clipboard as itself (bytes; a
/// larger one goes as its file alone).
const COPY_MOST: u64 = 128 << 20;

/// What a notification is of: what Copy offers, how its picture is
/// made, and whether it may be edited as a video. Kept with each file
/// saved; said by whoever saved it, never by its name (a recording may
/// be given any name, a video one ending ".gif").
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A video.
    Recording,
    /// A recording made as a GIF.
    Gif,
    /// A screenshot.
    Picture,
}

impl Kind {
    /// A recording (a video or a GIF made of one): what plays.
    fn plays(self) -> bool {
        matches!(self, Kind::Recording | Kind::Gif)
    }
}

/// What's known of a file Screenshot tells of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Identity {
    /// Just saved by Screenshot: the file as it was written (read from
    /// the file itself as it was).
    Written(FileId),
    /// Just saved, but not known as written (it changed as it took its
    /// name): shown, and nothing offered to do to it.
    Unknown,
    /// Named by whoever asked (`--after`): what's offered to do to it, only
    /// if Screenshot already kept that very file.
    Named,
}

/// Whether a notification is shown here at all. Not on an Agent Screen:
/// who watches one sees its pictures as a recording has them, and a
/// click meant for what shows there would land on a banner's Delete.
/// Nor for the Screenshot portal's (`--for-app`: the app that asked has
/// the picture), nor where whoever runs this says so (`--no-card`, a
/// script's own picture; `--no-notification`).
pub fn shown_here() -> bool {
    std::env::var_os("OLO_SCREEN").is_none() && !std::env::args_os().any(|a| a == "--for-app" || a == "--no-card" || a == "--no-notification")
}

/// Keep Screenshot's banners off the screen until the frame arrives.
/// The notes stay in the list with their actions and read state intact.
pub fn put_away() -> Option<olo_kit::notify::CaptureHold> {
    let hold = olo_kit::notify::begin_capture(ENTRY, AWAY_WITHIN);
    if hold.is_none() {
        tracing::debug!("screenshot: its banners weren't seen to go before the picture");
    }
    hold
}

/// A picture's MIME type by its name: what Copy offers it as.
fn picture_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_string_lossy().to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Whether the open file is a GIF by what it holds (its first bytes say
/// so), for one whose recorder didn't say.
fn gif_by_its_bytes(file: &std::fs::File) -> bool {
    use std::os::unix::fs::FileExt as _;
    let mut head = [0u8; 6];
    file.read_exact_at(&mut head, 0).is_ok() && (&head == b"GIF87a" || &head == b"GIF89a")
}

/// A file opened to be read, never through a link and never waited on
/// (a pipe given its name), if it's a file of its own: for one whose
/// receipt isn't known.
fn open_plain(path: &Path) -> Option<std::fs::File> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).ok()?;
    file.metadata().is_ok_and(|m| m.file_type().is_file()).then_some(file)
}

/// What a media reader reads the open `file` as: the very file opened,
/// whatever has its name since (each reader its own, opened again
/// through the descriptor, which this keeps open while it's used).
fn input_of(file: &std::sync::Arc<std::fs::File>, path: &Path) -> olo_preview::input::Input {
    let file = file.clone();
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    olo_preview::input::Input::new(&ext, &path.display().to_string(), move || {
        let f = std::fs::File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        let size = f.metadata()?.len();
        Ok((Box::new(f) as Box<dyn olo_preview::input::ReadSeek>, size))
    })
}

/// A picture file's size in pixels, from its header, read from the open
/// file.
fn dimensions_of(file: &std::sync::Arc<std::fs::File>) -> Option<(u32, u32)> {
    let f = std::fs::File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    image::ImageReader::new(std::io::BufReader::new(f)).with_guessed_format().ok()?.into_dimensions().ok()
}

/// "4.2 MB".
fn bytes(n: u64) -> String {
    use olo_kit::files::{SizeUnit, byte_count};
    match n {
        n if n >= 1 << 30 => SizeUnit::Gigabyte.format(n as f64 / f64::from(1u32 << 30), 1),
        n if n >= 1 << 20 => SizeUnit::Megabyte.format(n as f64 / f64::from(1u32 << 20), 1),
        n if n >= 1 << 10 => SizeUnit::Kilobyte.format((n >> 10) as f64, 0),
        n => byte_count(n),
    }
}

/// What's said of a file under its name: its size in pixels and its
/// bytes ("1280 × 800 · 4.2 MB"; a recording's length is on its picture).
fn details((width, height): (u32, u32), size: u64) -> String {
    let mut said = Vec::new();
    if width > 0 && height > 0 {
        said.push(format!("{width} × {height}"));
    }
    said.push(bytes(size));
    said.join(" · ")
}

fn recording_problem(fallback: Option<&str>, stopped_early: bool) -> Option<String> {
    let mut said = Vec::new();
    if let Some(encoder) = fallback {
        said.push(olo_kit::tr!("An encoder failed. Recording continued with {}.", encoder));
    }
    if stopped_early {
        said.push(olo_kit::words::tr("The recording stopped early. The part recorded so far was saved.").to_owned());
    }
    (!said.is_empty()).then(|| said.join("\n"))
}

/// An entry in a new private directory. Keep the directory open in case
/// its parent moves. Never recursively remove it, even on an error. It
/// might still hold the only copy of a recording.
struct Stage {
    dir: File,
    entry: PathBuf,
}

impl Stage {
    fn new(parent: &Path) -> io::Result<Self> {
        let folder = tempfile::Builder::new().prefix(".olo-trash-").permissions(fs::Permissions::from_mode(0o700)).tempdir_in(parent)?;
        let dir = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(folder.keep())?;
        let entry = PathBuf::from(format!("/proc/self/fd/{}/item", dir.as_raw_fd()));
        Ok(Self { dir, entry })
    }

    fn path(&self) -> PathBuf {
        fs::read_link(self.entry.parent().unwrap()).unwrap_or_else(|_| self.entry.parent().unwrap().to_owned())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let path = self.path();
        if FileId::of_file(&self.dir).is_some_and(|id| FileId::of(&path) == Some(id)) {
            let _ = fs::remove_dir(path);
        }
    }
}

fn changed(path: &Path) -> io::Error {
    io::Error::other(format!("{} is not the file Screenshot saved there", path.display()))
}

/// Move the selected file out of the way before a long copy. Only the
/// staged entry can be removed. A newer recording may already have the
/// original name by the time the copy finishes.
fn with_staged(path: &Path, id: FileId, publish: impl FnOnce(&Path, File) -> Result<File, Moved>) -> Result<File, Moved> {
    let dir = path.parent().ok_or_else(|| changed(path))?;
    let name = path.file_name().ok_or_else(|| changed(path))?;
    let held = File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path)?;
    let md = held.metadata()?;
    if !md.is_file() || FileId::of_meta(&md) != id {
        return Err(changed(path).into());
    }
    let stage = Stage::new(dir)?;
    rename_new(path, &stage.entry)?;
    let result = if id.still_at(&stage.entry) { publish(&stage.entry, held) } else { Err(changed(path).into()) };
    let error = match result {
        Ok(file) => return Ok(file),
        Err(error) => error,
    };
    // If publication failed or the entry changed between opening and
    // staging, put it back without overwriting anything.
    let restored = trash::move_into_free(dir, name, &stage.entry, |from, to| rename_new(from, to).map_err(Moved::Nowhere));
    let why = match restored {
        Ok(back) if back == path => return Err(error),
        Ok(back) => format!("the original is at {}", back.display()),
        Err(e) => format!("couldn't restore {} from {} ({e})", path.display(), stage.path().display()),
    };
    let explain = |e: io::Error| io::Error::other(format!("{e}. {why}"));
    Err(match error {
        Moved::There(e) => Moved::There(explain(e)),
        Moved::Nowhere(e) => Moved::Nowhere(explain(e)),
    })
}

/// The copy stays private until all its contents and permissions are
/// on disk. Once it has its final name the Trash record must stay, even
/// if a later sync or removal fails.
fn copy_across(staged: &Path, held: File, to: &Path) -> Result<File, Moved> {
    let mut source = File::open(format!("/proc/self/fd/{}", held.as_raw_fd()))?;
    let before = source.metadata()?;
    let id = FileId::of_meta(&before);
    let parent = to.parent().ok_or_else(|| changed(to))?;
    let destination = File::open(parent)?;
    let dir = PathBuf::from(format!("/proc/self/fd/{}", destination.as_raw_fd()));
    let stage = Stage::new(&dir)?;
    let mut copy = tempfile::NamedTempFile::new_in(stage.entry.parent().unwrap())?;
    let bytes = io::copy(&mut source, &mut copy)?;
    // A writer can still have the original open while the copy syncs.
    let unchanged = || -> io::Result<()> {
        let after = source.metadata()?;
        if bytes != before.len() || bytes != after.len() || before.modified()? != after.modified()? || before.permissions() != after.permissions() || !id.still_at(staged) {
            return Err(changed(staged));
        }
        Ok(())
    };
    copy.as_file().set_permissions(fs::Permissions::from_mode(before.permissions().mode() & 0o777))?;
    copy.as_file().sync_all()?;
    unchanged()?;
    let target = dir.join(to.file_name().ok_or_else(|| changed(to))?);
    let published = copy.persist_noclobber(&target).map_err(|e| e.error)?;
    destination.sync_all().map_err(Moved::There)?;
    if !FileId::of_meta(&published.metadata().map_err(Moved::There)?).still_at(to) {
        return Err(Moved::There(changed(to)));
    }
    unchanged().map_err(Moved::There)?;
    fs::remove_file(staged).map_err(Moved::There)?;
    Ok(published)
}

fn transfer(path: &Path, id: FileId, to: &Path) -> Result<File, Moved> {
    // Undo can try several names. Skip a taken one before staging or
    // copying a whole video. Publication still refuses a later arrival.
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::from_raw_os_error(libc::EEXIST).into());
    }
    with_staged(path, id, |staged, held| match rename_new(staged, to) {
        Ok(()) => Ok(held),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => copy_across(staged, held, to),
        Err(e) => Err(e.into()),
    })
}

pub(crate) fn rename_saved(path: &Path, id: FileId, to: &Path) -> io::Result<()> {
    with_staged(path, id, |staged, held| {
        rename_new(staged, to)?;
        Ok(held)
    })
    .map(drop)
    .map_err(io::Error::from)
}

pub(crate) fn trash_saved(path: &Path, id: FileId, trash: &Path) -> io::Result<Receipt> {
    if !id.still_at(path) {
        return Err(changed(path));
    }
    trash::move_to_trash_recorded(trash, path, path, || Ok(()), |from, to| transfer(from, id, to))
}

/// Undo claims the exact recording and its Trash record. Redo needs the
/// identity of the file that came back, which can change across disks.
pub(crate) fn put_back(receipt: &Receipt) -> io::Result<(PathBuf, FileId)> {
    let root = receipt.at.parent().and_then(Path::parent).ok_or_else(|| changed(&receipt.at))?;
    let _held = trash::hold_folders(&File::open(root)?, trash::Folders::Stay, &mut || Ok(()))?;
    let id = FileId::of(&receipt.at).ok_or_else(|| changed(&receipt.at))?;
    let claim = receipt.claim()?.ok_or_else(|| changed(&receipt.at))?;
    let origin = claim.origin();
    let dir = origin.parent().ok_or_else(|| changed(origin))?;
    let name = origin.file_name().ok_or_else(|| changed(origin))?;
    fs::create_dir_all(dir)?;
    let mut back = None;
    let path = trash::move_into_free(dir, name, &receipt.at, |from, to| {
        back = Some(transfer(from, id, to)?);
        Ok(())
    })?;
    claim.done();
    let id = back.as_ref().and_then(FileId::of_file).ok_or_else(|| changed(&path))?;
    Ok((path, id))
}

/// The file saved as `receipt` at `path`, opened: a file of its own (not
/// a link, a pipe or a device; never waited on) and the very one saved.
/// What's read from it is that file's, whatever has its name since.
pub(super) fn open_saved(path: &Path, receipt: FileId) -> Result<std::fs::File, String> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).map_err(|e| format!("couldn't open {}: {e}", path.display()))?;
    let m = file.metadata().map_err(|e| format!("couldn't open {}: {e}", path.display()))?;
    if !m.file_type().is_file() || FileId::of_meta(&m) != receipt {
        return Err(format!("{} is not the file Screenshot saved there (another has its name now): left alone", path.display()));
    }
    Ok(file)
}

/// One file Screenshot saved, as it was then (its receipt), and what it
/// is.
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
struct Kept {
    path: PathBuf,
    id: FileId,
    kind: Kind,
}

/// Where what Screenshot saved is kept (a line each), and the lock its
/// writers take.
fn record() -> (PathBuf, PathBuf) {
    let dir = olo_xdg::state_dir().join("screenshot");
    (dir.join("saved.jsonl"), dir.join("saved.lock"))
}

/// Holds `lock` (its file, made if need be) while `f` runs: two pictures
/// saved at once (two shortcuts pressed) each keep their line, and a
/// record made shorter never loses one.
fn locked<R>(lock: &Path, f: impl FnOnce() -> R) -> std::io::Result<R> {
    if let Some(dir) = lock.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lock)?;
    // SAFETY: flock on a descriptor we hold open for as long as it's held.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let r = f();
    // (Let go of with the file, closed as it's dropped.)
    drop(file);
    Ok(r)
}

/// What's kept, oldest first: each line read as bytes, one that isn't a
/// whole record (cut short by a crash, or not text) passed over, and
/// what follows it read all the same. Nothing kept yet: none.
fn read_kept(at: &Path) -> std::io::Result<Vec<Kept>> {
    let mut bytes = Vec::new();
    match std::fs::File::open(at) {
        Ok(mut f) => {
            f.read_to_end(&mut bytes)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }
    Ok(bytes.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice::<Kept>(line).ok()).collect())
}

/// Keeps `path`, just saved by Screenshot as the file `id` (read from
/// the file it wrote), as one of its own: what its notification's
/// actions may act on ([`act`]), for as long as it's that file. Past
/// `KEPT`, drop confirmed deletions and replacements. Past `KEPT_MOST`,
/// drop the oldest receipts.
/// The receipt its actions carry; None if it couldn't be kept (its
/// notification then offers nothing that couldn't be done).
pub fn remember(path: &Path, id: FileId, kind: Kind) -> Option<FileId> {
    match remember_in(&record(), path, id, kind) {
        Ok(()) => Some(id),
        Err(e) => {
            eprintln!("olo-screenshot: couldn't keep {} as one of Screenshot's (its notification offers nothing to do to it): {e}", path.display());
            None
        }
    }
}

fn remember_in((at, lock): &(PathBuf, PathBuf), path: &Path, id: FileId, kind: Kind) -> std::io::Result<()> {
    locked(lock, || -> std::io::Result<()> {
        let mut kept = read_kept(at)?;
        kept.retain(|k| k.path != path || k.id != id);
        kept.push(Kept { path: path.to_owned(), id, kind });
        if kept.len() > KEPT {
            use std::os::unix::fs::MetadataExt as _;
            let mut devices = std::collections::HashMap::new();
            kept.retain(|k| {
                if k.path == path && k.id == id {
                    return true;
                }
                match std::fs::symlink_metadata(&k.path) {
                    Ok(m) => m.dev() != k.id.0 || (m.is_file() && FileId::of_meta(&m) == k.id),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // An unplugged drive can leave an empty mount point.
                        let Some(parent) = k.path.parent() else { return true };
                        let dev = devices.entry(parent.to_owned()).or_insert_with(|| std::fs::metadata(parent).ok().map(|m| m.dev()));
                        *dev != Some(k.id.0)
                    }
                    Err(_) => true,
                }
            });
        }
        if kept.len() > KEPT_MOST {
            kept.drain(..kept.len() - KEPT_MOST);
        }
        // (Written whole and put in its place: read at any moment, it's
        // what was or what is, and a line cut short is gone with it.)
        let mut text = Vec::new();
        for k in &kept {
            serde_json::to_writer(&mut text, k)?;
            text.push(b'\n');
        }
        let new = at.with_extension("jsonl.new");
        let mut f = std::fs::File::create(&new)?;
        f.write_all(&text)?;
        f.sync_all()?;
        std::fs::rename(&new, at)
    })?
}

/// What Screenshot saved as `receipt` at `path`, if it did.
fn kept(at: &Path, path: &Path, receipt: FileId) -> Option<Kind> {
    read_kept(at).ok()?.into_iter().rev().find(|k| k.path == path && k.id == receipt).map(|k| k.kind)
}

/// The file at `path` now, if Screenshot saved it (and it's still that
/// file): its receipt and what it is.
fn kept_now(at: &Path, path: &Path) -> Option<(FileId, Kind)> {
    // (Its own entry, never a link's target: as everything else that acts
    // on a saved file looks at it, `FileId::still_at`, `open_saved`.)
    let id = std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file()).map(|m| FileId::of_meta(&m))?;
    kept(at, path, id).map(|kind| (id, kind))
}

/// The poster files the recordings kept are shown with (by name).
fn posters_kept(at: &Path) -> std::collections::HashSet<String> {
    read_kept(at).unwrap_or_default().into_iter().filter(|k| k.kind.plays()).map(|k| poster_name(k.id)).collect()
}

fn poster_name(id: FileId) -> String {
    format!("{id}.png")
}

/// When a recording's picture is taken: a tenth of the way, a second at
/// most (past a countdown's last frame); a second in if it's not known
/// how long it is.
fn poster_at(seconds: Option<f64>) -> f64 {
    seconds.map_or(1.0, |s| (s * 0.1).min(1.0))
}

/// The Library reads the recording it opened, even after a rename.
/// For a GIF, show the first frame even if its delay is zero.
pub(super) fn library_frame(file: std::fs::File, path: &Path) -> (Option<f64>, Option<image::RgbaImage>) {
    if gif_by_its_bytes(&file) {
        return (None, gif_frame(file, 0.0));
    }
    let input = input_of(&std::sync::Arc::new(file), path);
    let seconds = olo_preview::video::probe(&input).ok().and_then(|i| i.duration);
    let at = seconds.map_or(0.0, |s| (s * 0.1).min(1.0));
    let picture = olo_preview::video::picture_at(&input, at).ok().and_then(|b| image::RgbaImage::from_raw(b.size[0] as u32, b.size[1] as u32, b.rgba.clone()));
    (seconds, picture)
}

/// Read through the requested moment, keeping the last frame we can
/// afford. A GIF with zero delays can have any number of frames at 0.
fn gif_frame(file: std::fs::File, at: f64) -> Option<image::RgbaImage> {
    use image::{AnimationDecoder as _, ImageDecoder as _};
    let file = std::io::BufReader::new(file);
    let mut decoder = image::codecs::gif::GifDecoder::new(file).ok()?;
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    if pixels == 0 || pixels > 16 * 1024 * 1024 || w.max(h) > 16384 {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(192 * 1024 * 1024);
    decoder.set_limits(limits).ok()?;
    // Olo writes at most 50 frames a second. Cap both the number of
    // frames and the total area composited to make one small preview.
    let frames = (64 * 1024 * 1024 / pixels).min(64) as usize;
    let mut shown = None;
    let mut start = 0.0;
    for frame in decoder.into_frames().take(frames) {
        let Ok(frame) = frame else { break };
        let (n, d) = frame.delay().numer_denom_ms();
        start += f64::from(n) / f64::from(d.max(1)) / 1000.0;
        shown = Some(frame.into_buffer());
        if start > at || at == 0.0 {
            break;
        }
    }
    shown
}

/// A recording's picture, a moment in ([`poster_at`]), made small in
/// Screenshot's cache for its notification to show (the video is what's
/// dragged out): read from the open `file` (`path`'s, as it was opened),
/// a GIF's frame where it's one (`kind`). Those of recordings no longer
/// kept go as new ones are made, once they're old.
fn poster(file: &std::sync::Arc<std::fs::File>, path: &Path, kind: Kind, id: FileId, seconds: Option<f64>) -> Option<PathBuf> {
    let dir = olo_xdg::cache_dir().join("screenshot").join("posters");
    std::fs::create_dir_all(&dir).ok()?;
    sweep(&dir, &posters_kept(&record().0));
    let out = dir.join(poster_name(id));
    if out.is_file() {
        return Some(out);
    }
    let at = poster_at(seconds);
    let picture = if kind == Kind::Gif {
        gif_frame(std::fs::File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?, at)?
    } else {
        let frame = olo_preview::video::picture_at(&input_of(file, path), at).ok()?;
        image::RgbaImage::from_raw(frame.size[0] as u32, frame.size[1] as u32, frame.rgba.clone())?
    };
    if picture.width() == 0 || picture.height() == 0 {
        return None;
    }
    let k = (POSTER as f32 / picture.width().max(picture.height()) as f32).min(1.0);
    let (w, h) = (((picture.width() as f32 * k).round() as u32).max(1), ((picture.height() as f32 * k).round() as u32).max(1));
    let small = if k < 1.0 { image::imageops::thumbnail(&picture, w, h) } else { picture };
    // (Whole or not at all: the notifications read it as it's told of.
    // Written into a file of its own, made exclusively, so another making
    // the same poster at once, a recorder and an old helper's note, never
    // shares it; put in place over nothing, and if another put it there
    // first, that one is the poster. Removed however it fails.)
    let place = Place::new(&out, false).ok()?;
    let (mut part, file) = place.part().ok()?;
    let mut w = std::io::BufWriter::new(file);
    small.write_to(&mut w, image::ImageFormat::Png).ok()?;
    w.into_inner().ok()?.sync_all().ok()?;
    match part.put_at(out.file_name()?, libc::RENAME_NOREPLACE) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => None,
        // (Its own, or one made by another meanwhile: where that folder is
        // now, should it have been moved.)
        _ => Some(place.folder_now().ok()?.join(out.file_name()?)),
    }
}

/// Posters past `POSTERS_KEPT` go, but those of recordings still kept
/// (a pinned one's, a month on, as well).
fn sweep(dir: &Path, keep: &std::collections::HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = std::time::SystemTime::now();
    for e in entries.flatten() {
        if keep.contains(&*e.file_name().to_string_lossy()) {
            continue;
        }
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age > POSTERS_KEPT);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// What a notification of a saved file says and does.
struct Saved<'a> {
    path: &'a Path,
    kind: Kind,
    /// The file as it was saved, as kept: what its actions act on. None:
    /// one not known to be Screenshot's, which is shown but offers
    /// nothing to do to it.
    receipt: Option<FileId>,
    /// The picture it shows (a recording's poster).
    picture: Option<PathBuf>,
    /// "1280 × 800 · 4.2 MB".
    details: String,
    /// A recording's length, shown on its picture.
    length: Option<f64>,
    /// What went wrong on the way (an encoder that failed).
    problem: Option<String>,
}

impl Saved<'_> {
    /// The notification: its name, what it is, its picture (dragged out,
    /// the file), and its actions, each saying what it runs once this
    /// program has gone (`--saved ACTION PATH RECEIPT`, the same as now).
    fn note(&self) -> Note {
        let name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let body = match &self.problem {
            Some(problem) => format!("{}\n{problem}", self.details),
            None => self.details.clone(),
        };
        let mut note = Note::new(name).body(body);
        if let Some(picture) = &self.picture
            && picture.to_str().is_some()
        {
            note = note.image(picture);
        }
        if let Some(s) = self.length {
            note = note.length(s);
        }
        // (One not known to be Screenshot's: shown, never handed on, and
        // nothing offered to do to it.)
        // A replacement character in an action would name a different file.
        let Some(p) = self.path.to_str() else { return note.shown_only() };
        let Some(receipt) = self.receipt else { return note.file(self.path).shown_only() };
        let args = |action: &str| ["--saved".to_owned(), action.to_owned(), p.to_owned(), receipt.to_string()];
        note = note.file_as(self.path, receipt).action("default", olo_kit::words::tr("Open")).shows(args("open")).action("copy", olo_kit::words::tr("Copy")).runs("copy", args("copy"));
        // (A video's, in Viewer's editor: a GIF opens there as a picture.)
        if self.kind == Kind::Recording {
            note = note.action("edit", olo_kit::words::tr("Edit")).runs("edit", args("edit"));
        }
        note.action("show", olo_kit::words::tr("Show in Tracker")).runs("show", args("show")).action("delete", olo_kit::words::tr("Delete")).runs("delete", args("delete")).apart("delete")
    }
}

/// A notification of a saved file, ready to send: made where the file
/// was saved (what it says read from the file, its receipt kept), so
/// what waits on the clipboard only sends it.
pub struct Prepared {
    note: Note,
    path: PathBuf,
    receipt: Option<FileId>,
}

/// The notification of `path`, a picture or a recording (`made`) just
/// saved by Screenshot (`Identity::Written`: the file as written): kept
/// as one of Screenshot's own ([`remember`]), its actions carrying that
/// receipt. Not known as written (`Unknown`), or named by whoever asked
/// (`Named`, `--after`, from a recorder started before an upgrade, and
/// not a file Screenshot already kept as it is now), it's shown, never
/// handed on, with nothing to do to it. What it says is read from the
/// file opened once (never through a link, never waited on: a pipe given
/// its name holds nothing up) and checked as opened; what can't be read
/// isn't said (its name and nothing else, rather than no note). None
/// where it isn't to be told ([`shown_here`]).
pub fn prepare(path: &Path, identity: Identity, kind: Kind, made: Option<&crate::recording::Made>) -> Option<Prepared> {
    if !shown_here() {
        return None;
    }
    // (Whole from the root: what's dragged out, copied and deleted is a
    // file's address, and a name alone is nobody's.)
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let (receipt, kind) = match identity {
        Identity::Written(id) => (remember(&path, id, kind), kind),
        Identity::Unknown => (None, kind),
        Identity::Named => kept_now(&record().0, &path).map_or((None, kind), |(id, kind)| (Some(id), kind)),
    };
    let opened = match receipt {
        Some(id) => open_saved(&path, id).ok(),
        None => open_plain(&path),
    };
    // (A recording named by whoever asked: a GIF by what it holds.)
    let kind = if identity == Identity::Named && receipt.is_none() && kind == Kind::Recording && opened.as_ref().is_some_and(gif_by_its_bytes) { Kind::Gif } else { kind };
    let size = opened.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
    let opened = opened.map(std::sync::Arc::new);
    let (seconds, dims) = match (kind, made, &opened) {
        (Kind::Recording | Kind::Gif, Some(m), _) => (Some(m.seconds), (m.width, m.height)),
        (_, _, None) => (None, (0, 0)),
        (Kind::Picture | Kind::Gif, _, Some(f)) => (None, dimensions_of(f).unwrap_or((0, 0))),
        (Kind::Recording, None, Some(f)) => match olo_preview::video::probe(&input_of(f, &path)) {
            Ok(info) => (info.duration, (info.width, info.height)),
            Err(_) => (None, (0, 0)),
        },
    };
    let picture = match (kind, &opened) {
        (Kind::Picture, Some(_)) => Some(path.clone()),
        (Kind::Recording | Kind::Gif, Some(f)) => FileId::of_file(f).and_then(|id| poster(f, &path, kind, id, seconds)),
        (_, None) => None,
    };
    // A capture from a shortcut need not have opened a window.
    olo_kit::words::choose();
    let problem = made.and_then(|m| recording_problem(m.encoder_note.as_ref().map(|_| m.encoder.as_str()), m.stopped_early.is_some()));
    let length = seconds.filter(|_| kind.plays());
    let note = Saved { path: &path, kind, receipt, picture, details: details(dims, size), length, problem }.note();
    Some(Prepared { note, path, receipt })
}

impl Prepared {
    pub fn on_output(mut self, output: Option<String>) -> Self {
        if let Some(output) = output {
            self.note = self.note.on_output(output);
        }
        self
    }

    /// Sends it. Its actions come back here while this program runs,
    /// each done as it would be once it has gone: by Screenshot started
    /// again for it. Keep what's given for as long as the program runs,
    /// and say [`sent`] before it ends.
    pub fn send(self) -> Notifier {
        let Prepared { note, path, receipt } = self;
        // While this runs, a click on it is this program's to answer: done
        // as the centre would once it has gone (Copy then takes the
        // clipboard from this program, which ends).
        let notes = Notifier::with_events("Screenshot", ENTRY, move |e| {
            if let (NoteEvent::Action { key, .. }, Some(receipt)) = (e, receipt) {
                again(if key == "default" { "open" } else { &key }, &path, receipt);
            }
        });
        notes.show_after_capture(note);
        notes
    }
}

/// [`prepare`] and [`Prepared::send`], at once.
pub fn tell(path: &Path, identity: Identity, kind: Kind, made: Option<&crate::recording::Made>) -> Option<Notifier> {
    prepare(path, identity, kind, made).map(|p| p.on_output(made.and_then(|m| m.display.clone())).send())
}

/// Screenshot started again to do `action` to the file saved as
/// `receipt` at `path` (`--saved`), on its own: what the notifications
/// centre starts once this has gone. The program installed now, as the
/// centre finds it (this one's own, replaced by an upgrade while it held
/// the clipboard, is "… (deleted)").
fn again(action: &str, path: &Path, receipt: FileId) {
    let Some(exe) = olo_xdg::find_program(ENTRY) else {
        eprintln!("olo-screenshot: couldn't {action} {}: Screenshot isn't installed", path.display());
        return;
    };
    let argv = [exe.into_os_string(), "--saved".into(), action.into(), path.as_os_str().to_owned(), receipt.to_string().into()];
    if let Err(e) = olo_xdg::open::spawn(&argv) {
        eprintln!("olo-screenshot: couldn't {action} {}: {e}", path.display());
    }
}

/// Waits (a little, at most) for `notes`' notification to have been
/// sent, and a click on it as it showed done: a program about to end.
/// Said if it wasn't.
pub fn sent(notes: Option<&Notifier>) {
    if let Some(n) = notes
        && !n.delivered(SENT_WITHIN)
    {
        eprintln!("olo-screenshot: its notification wasn't seen sent (no notifications running?)");
    }
}

/// `--saved ACTION PATH RECEIPT`, just those: what a saved file's
/// notification does (`open`, `copy`, `show`, `delete`, a video's
/// `edit`) to the file saved as RECEIPT at PATH, here or after this
/// program has gone (the notifications centre starts it so). Copy holds
/// the clipboard, with no window, until something else is copied.
pub fn act_on(args: &[String]) -> i32 {
    let [flag, action, path, receipt] = args else {
        eprintln!("olo-screenshot: --saved takes what to do (open, copy, show, delete, edit), the file's path and its receipt, and nothing else");
        return 2;
    };
    let Some(receipt) = (flag == "--saved").then(|| FileId::parse(receipt)).flatten() else {
        eprintln!("olo-screenshot: --saved {action} {path}: that's not a receipt Screenshot gives ({receipt})");
        return 2;
    };
    match act(action, Path::new(path), receipt) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("olo-screenshot: {e}");
            1
        }
    }
}

/// Does `action` to the file Screenshot saved as `receipt` at `path`,
/// while it's still that file: anything else is left alone, whoever
/// asks.
pub fn act(action: &str, path: &Path, receipt: FileId) -> Result<(), String> {
    act_in(&record().0, action, path, receipt, &trash::trash_dir(), |path| {
        if !shown_here() {
            return;
        }
        // The notification starts a separate process with no window to
        // load the language for it.
        olo_kit::words::start(&olo_kit::settings::current().map(|s| s.language).unwrap_or_default());
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let note = Note::new(olo_kit::style::one_line(&name).into_owned()).body(olo_kit::tr!("Screenshot can’t find the original file. It may have moved or changed."));
        let notes = Notifier::with_events("Screenshot", ENTRY, |_| {});
        notes.show_after_capture(note);
        sent(Some(&notes));
    })
}

fn act_in(at: &Path, action: &str, path: &Path, receipt: FileId, trash: &Path, unavailable: impl FnOnce(&Path)) -> Result<(), String> {
    let refused = || format!("{} is not a picture or a recording Screenshot saved (or not that one any more): left alone", path.display());
    if !path.is_absolute() {
        return Err(refused());
    }
    let Some(kind) = kept(at, path, receipt) else { return Err(refused()) };
    // Only a receipt we issued can put a file's name on the screen.
    if !receipt.still_at(path) {
        if matches!(action, "open" | "show" | "copy" | "delete") || (action == "edit" && kind == Kind::Recording) {
            unavailable(path);
        }
        return Err(refused());
    }
    match action {
        "open" => {
            // The notification starts a separate command that exits after opening the file.
            let mut scopes = olo_xdg::scope::Pending::default();
            olo_xdg::open::open_activated_in(&olo_xdg::open::Target::Path(path.to_owned()), |_| None, Some(&mut scopes)).map_err(|e| format!("couldn't open {}: {e}", path.display()))?;
            scopes.finish();
            Ok(())
        }
        "show" => olo_kit::tracker::open(path).map(|_| ()).map_err(|e| format!("couldn't show {} in Tracker: {e}", path.display())),
        "edit" if kind == Kind::Recording => {
            let Some(path_text) = path.to_str() else { return Err(refused()) };
            let viewer = olo_xdg::find_program("olo-viewer").ok_or("no Viewer to edit it in")?;
            // Older Viewers ignore extra -- options and still see exactly one file.
            olo_xdg::open::spawn(&[viewer.into_os_string(), "--edit".into(), format!("--saved-recording={receipt}").into(), path_text.into()]).map_err(|e| format!("couldn't open the editor: {e}"))
        }
        // (In the Trash, which Tracker restores from.)
        "delete" => trash_saved(path, receipt, trash).map(|_| ()).map_err(|e| format!("couldn’t move {} to the Trash ({e})", path.display())),
        // The file on the clipboard (as a file manager copies it), a
        // picture as the picture itself first (what a chat or an editor
        // pastes), read from the very file saved; held, with no window,
        // until something else is copied.
        "copy" => {
            let clip = copied(path, receipt, kind)?;
            held_clipboard::hold(clip).map_err(|e| format!("couldn't copy {}: {e}", path.display()))
        }
        other => Err(format!("--saved {other}: not something this file's notification does")),
    }
}

/// What Copy puts on the clipboard for the file saved as `receipt` (and
/// what a screenshot just saved puts there itself): a
/// picture's bytes (read from that file, opened once; never past
/// `COPY_MOST`, however it grows as it's read: then the file alone),
/// then the file (a recording: the file alone).
fn copied(path: &Path, receipt: FileId, kind: Kind) -> Result<held_clipboard::Clip, String> {
    let file = open_saved(path, receipt)?;
    let mut clip = held_clipboard::Clip::new();
    if kind == Kind::Picture
        && let Some(mime) = picture_type(path)
        && file.metadata().is_ok_and(|m| m.len() <= COPY_MOST)
    {
        let mut data = Vec::new();
        (&file).take(COPY_MOST + 1).read_to_end(&mut data).map_err(|e| format!("couldn't read {}: {e}", path.display()))?;
        if data.len() as u64 <= COPY_MOST {
            clip.push((mime.to_owned(), data.into()));
        }
    }
    clip.extend(held_clipboard::files(&[path.to_owned()], false));
    Ok(clip)
}

/// What a picture just saved puts on the clipboard: as its Copy does (the
/// picture, the file, its path as text), else its path alone. Its path
/// goes under every name of text either way, as when it was the path
/// alone (STRING and TEXT too).
pub fn just_saved(path: &Path, receipt: FileId) -> held_clipboard::Clip {
    let text = held_clipboard::text(&path.display().to_string());
    let Ok(mut clip) = copied(path, receipt, Kind::Picture) else { return text };
    for (mime, data) in text {
        if !clip.iter().any(|(m, _)| *m == mime) {
            clip.push((mime, data));
        }
    }
    clip
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of a test's own, gone when it's done.
    struct Scratch(tempfile::TempDir);

    impl Scratch {
        fn new(what: &str) -> Scratch {
            Scratch(crate::test_dir::new(&format!("olo-shot-saved-{what}-")))
        }

        fn record(&self) -> (PathBuf, PathBuf) {
            (self.0.path().join("state").join("saved.jsonl"), self.0.path().join("state").join("saved.lock"))
        }

        fn trash(&self) -> PathBuf {
            self.0.path().join("trash")
        }

        /// What's in the folder (but the test's own state and trash).
        fn names(&self) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(&self.0).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != "state" && n != "trash").collect();
            v.sort();
            v
        }
    }

    #[test]
    fn the_recording_banner_translates_its_actions_and_keeps_the_saved_file_commands() {
        crate::test_language::in_language("de", || {
            let path = Path::new("/Videos/O'Neil.mp4");
            let note = Saved {
                path,
                kind: Kind::Recording,
                receipt: Some(FileId(66305, 42, 7)),
                picture: None,
                details: details((1280, 800), 4_400_000),
                length: Some(6.0),
                problem: recording_problem(Some("Open"), true),
            }
            .note();
            assert_eq!(note.summary, "O'Neil.mp4");
            assert_eq!(
                note.body,
                "1280 × 800 · 4,2 MB\nEin Encoder ist ausgefallen. Die Aufnahme wurde mit Open fortgesetzt.\nDie Aufnahme endete vorzeitig. Der bisher aufgenommene Teil wurde gesichert."
            );
            let actions: Vec<_> = note.actions.iter().map(|(k, l)| (k.as_str(), l.as_str())).collect();
            assert_eq!(actions, [("default", "Öffnen"), ("copy", "Kopieren"), ("edit", "Bearbeiten"), ("show", "In Tracker zeigen"), ("delete", "Löschen")]);
            assert_eq!(note.shows, ["--saved", "open", "/Videos/O'Neil.mp4", "66305-42-7"]);
            for action in ["copy", "edit", "show", "delete"] {
                let args = &note.runs.iter().find(|(key, _)| key == action).unwrap().1;
                assert_eq!(args.as_slice(), ["--saved", action, "/Videos/O'Neil.mp4", "66305-42-7"]);
            }
        });
    }

    #[test]
    fn says_how_big() {
        assert_eq!(bytes(900), "900 bytes");
        assert_eq!(bytes(52 * 1024), "52 KB");
        assert_eq!(bytes(4_400_000), "4.2 MB");
        assert_eq!(details((2560, 1600), 412 * 1024), "2560 × 1600 · 412 KB");
        assert_eq!(details((1280, 800), 4_400_000), "1280 × 800 · 4.2 MB");
        assert_eq!(details((0, 0), 10), "10 bytes");
        assert_eq!((poster_at(Some(4.0)), poster_at(Some(60.0)), poster_at(None)), (0.4, 1.0, 1.0));
    }

    #[test]
    fn a_pictures_type_is_told_by_its_name() {
        for (name, mime) in [
            ("screenshot3.png", Some("image/png")),
            ("Shot.JPG", Some("image/jpeg")),
            ("a.webp", Some("image/webp")),
            ("a.tiff", Some("image/tiff")),
            ("a.bmp", Some("image/bmp")),
            ("recording2.mp4", None),
            ("none", None),
        ] {
            assert_eq!(picture_type(Path::new(name)), mime, "{name}");
        }
    }

    /// A screenshot's notification: its name, what it is, its picture dragged out as the file, Open on a
    /// click, and each action saying what it runs once this program has gone, with the receipt of the very
    /// file saved; Delete set apart. A recording's shows its poster and its length, drags out its video, and
    /// has Edit (a GIF's doesn't: Viewer opens a GIF as a picture). One not known to be Screenshot's offers
    /// nothing to do to it.
    #[test]
    fn what_a_saved_files_notification_says_and_does() {
        let path = Path::new("/home/a/Pictures/screenshot4.png");
        let receipt = Some(FileId(66305, 42, 7));
        let shot = Saved { path, kind: Kind::Picture, receipt, picture: Some(path.to_owned()), details: "2560 × 1600 · 412 KB".into(), length: None, problem: None };
        let note = shot.note();
        assert_eq!((note.summary.as_str(), note.body.as_str()), ("screenshot4.png", "2560 × 1600 · 412 KB"));
        assert_eq!((note.look.image.as_deref(), note.look.file.as_deref(), note.look.apart.as_deref()), (Some(path.to_str().unwrap()), Some(path.to_str().unwrap()), Some("delete")));
        assert_eq!(note.actions.iter().map(|(k, l)| format!("{k}:{l}")).collect::<Vec<_>>(), ["default:Open", "copy:Copy", "show:Show in Tracker", "delete:Delete"]);
        assert_eq!(note.shows, ["--saved", "open", "/home/a/Pictures/screenshot4.png", "66305-42-7"]);
        let runs: Vec<String> = note.runs.iter().map(|(k, a)| format!("{k}={}", a.join(" "))).collect();
        assert_eq!(
            runs,
            [
                "copy=--saved copy /home/a/Pictures/screenshot4.png 66305-42-7",
                "show=--saved show /home/a/Pictures/screenshot4.png 66305-42-7",
                "delete=--saved delete /home/a/Pictures/screenshot4.png 66305-42-7"
            ]
        );
        assert_eq!(note.look.length, None);
        // (Its file as written goes with it: the service takes the file only while it's that one.)
        assert_eq!((note.look.file_id, note.look.shown_only), (receipt, false));
        // Not known to be Screenshot's: shown, never handed on, and nothing offered.
        let unknown = Saved { receipt: None, ..shot }.note();
        assert!(unknown.actions.is_empty() && unknown.runs.is_empty() && unknown.shows.is_empty() && unknown.look.apart.is_none());
        assert_eq!((unknown.look.file.as_deref(), unknown.look.shown_only, unknown.look.file_id), (Some(path.to_str().unwrap()), true, None));
        assert_eq!(unknown.look.dragged(), None, "a file Screenshot can't vouch for is offered as a drag");
        let video = Path::new("/home/a/Videos/Screen Recording 1.mp4");
        let poster = PathBuf::from("/home/a/.cache/olo/screenshot/posters/1-2-3.png");
        let rec = Saved { path: video, kind: Kind::Recording, receipt, picture: Some(poster.clone()), details: "1280 × 800".into(), length: Some(12.2), problem: Some("Stopped early.".into()) };
        let note = rec.note();
        assert_eq!((note.look.image, note.look.file.as_deref()), (Some(poster.to_string_lossy().into_owned()), Some(video.to_str().unwrap())));
        assert_eq!((note.body.as_str(), note.look.length), ("1280 × 800\nStopped early.", Some(12)));
        assert!(note.actions.iter().any(|(k, _)| k == "edit") && note.runs.iter().any(|(k, a)| k == "edit" && a[1] == "edit"));
        // A GIF is one by what made it, whatever its name: no Edit; a video named ".gif" keeps it.
        let made = |path, kind| Saved { path, kind, receipt, picture: Some(poster.clone()), details: String::new(), length: None, problem: None }.note();
        let gif = made(Path::new("/home/a/Videos/Screen Recording 2.mp4"), Kind::Gif);
        assert!(!gif.actions.iter().any(|(k, _)| k == "edit") && !gif.runs.iter().any(|(k, _)| k == "edit"));
        let named_gif = made(Path::new("/home/a/Videos/demo.gif"), Kind::Recording);
        assert!(named_gif.actions.iter().any(|(k, _)| k == "edit"));
        use std::os::unix::ffi::OsStrExt as _;
        let invalid = made(Path::new(std::ffi::OsStr::from_bytes(b"/home/a/Videos/demo\xff.mp4")), Kind::Recording);
        assert!(invalid.actions.is_empty() && invalid.look.file.is_none(), "the lossy path names another possible recording");
    }

    /// Screenshot acts only on the very file a save made, while it's still that file: screenshot A deleted,
    /// and B saved under its name since, A's actions (its old row in the list) leave B alone, B's own work;
    /// a file it never saved, or a receipt for another, never was. Its record keeps the newest.
    #[test]
    fn only_the_file_a_save_made_is_acted_on() {
        let s = Scratch::new("acted");
        let rec = s.record();
        let shot = s.0.path().join("screenshot1.png");
        std::fs::write(&shot, b"one").unwrap();
        let a = FileId::of(&shot).unwrap();
        let other = s.0.path().join("notes.txt");
        let unexpected = |_: &Path| panic!("unexpected warning");
        std::fs::write(&other, b"mine").unwrap();
        assert_eq!(kept(&rec.0, &shot, a), None, "nothing kept yet");
        assert!(act_in(&rec.0, "delete", &shot, a, &s.trash(), unexpected).is_err() && shot.exists());
        remember_in(&rec, &shot, a, Kind::Picture).unwrap();
        assert_eq!(kept(&rec.0, &shot, a), Some(Kind::Picture));
        let theirs = FileId::of(&other).unwrap();
        assert!(act_in(&rec.0, "delete", &other, theirs, &s.trash(), unexpected).is_err() && other.exists(), "never Screenshot's");
        assert!(act_in(&rec.0, "delete", &shot, theirs, &s.trash(), unexpected).is_err() && shot.exists(), "a receipt for another file");
        // A deleted (to the Trash), and B saved under its name.
        std::fs::rename(&shot, s.0.path().join("trashed.png")).unwrap();
        let mut warned = None;
        assert!(act_in(&rec.0, "copy", &shot, a, &s.trash(), |p| warned = Some(p.to_owned())).is_err());
        assert_eq!(warned.as_ref(), Some(&shot));
        std::fs::write(&shot, b"two").unwrap();
        let b = FileId::of(&shot).unwrap();
        assert_ne!(a, b);
        remember_in(&rec, &shot, b, Kind::Picture).unwrap();
        // A's Delete (and Copy, Open, Show) leave B alone…
        for action in ["delete", "copy", "open", "show"] {
            let mut warned = None;
            let r = act_in(&rec.0, action, &shot, a, &s.trash(), |p| warned = Some(p.to_owned()));
            assert!(r.is_err(), "{action} with A's receipt: {r:?}");
            assert_eq!(warned.as_ref(), Some(&shot), "{action} should explain why it failed");
        }
        assert_eq!(std::fs::read(&shot).unwrap(), b"two");
        assert_eq!(s.names(), ["notes.txt", "screenshot1.png", "trashed.png"], "nothing left aside");
        // …and B's own Delete takes B to the Trash.
        act_in(&rec.0, "delete", &shot, b, &s.trash(), unexpected).unwrap();
        assert!(!shot.exists() && std::fs::read(s.trash().join("files/screenshot1.png")).unwrap() == b"two");
        assert_eq!(s.names(), ["notes.txt", "trashed.png"]);
        // Not a whole path, or not something it does.
        assert!(act_in(&rec.0, "delete", Path::new("screenshot1.png"), b, &s.trash(), unexpected).is_err());
        assert!(act_in(&rec.0, "edit", &shot, b, &s.trash(), unexpected).is_err(), "a picture isn't edited as a video");
    }

    /// Whatever has the file's name as Delete comes to it: moved aside, found not to be the file saved, put
    /// back where it was (or, if another has come there since, left where it is and said so); never in the
    /// Trash. A copy reads the very file saved, never what has its name since, and never waits on a pipe.
    #[test]
    fn delete_and_copy_take_only_the_file_saved() {
        let s = Scratch::new("aside");
        let shot = s.0.path().join("screenshot2.png");
        std::fs::write(&shot, b"saved").unwrap();
        let saved = FileId::of(&shot).unwrap();
        std::fs::rename(&shot, s.0.path().join("elsewhere.png")).unwrap();
        std::fs::write(&shot, b"another").unwrap();
        // (Never moved at all, not even for a moment: its inode's change time is as it was.)
        let ctime = |p: &Path| {
            std::os::unix::fs::MetadataExt::ctime_nsec(&std::fs::symlink_metadata(p).unwrap()) + 1_000_000_000 * std::os::unix::fs::MetadataExt::ctime(&std::fs::symlink_metadata(p).unwrap())
        };
        let before = ctime(&shot);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let e = trash_saved(&shot, saved, &s.trash()).unwrap_err();
        assert!(e.to_string().contains("not the file Screenshot saved"), "{e}");
        assert_eq!(std::fs::read(&shot).unwrap(), b"another");
        assert_eq!(ctime(&shot), before, "the newer file was moved, if only for a moment");
        assert_eq!(s.names(), ["elsewhere.png", "screenshot2.png"]);
        assert!(!s.0.path().join("trash").exists());
        // Copy: the file saved, by its descriptor; another of its name, a link or a pipe, refused.
        let back = s.0.path().join("screenshot3.png");
        std::fs::write(&back, b"\x89PNG three").unwrap();
        let three = FileId::of(&back).unwrap();
        let clip = copied(&back, three, Kind::Picture).unwrap();
        assert_eq!(clip.first().map(|(m, d)| (m.as_str(), d.to_vec())), Some(("image/png", b"\x89PNG three".to_vec())));
        assert!(clip.iter().any(|(m, _)| m == "text/uri-list"));
        // The shortcut's and Save's: that, and the path under each name of
        // text a path alone had (a program that asks for STRING alone).
        let shortcut = just_saved(&back, three);
        assert_eq!(shortcut.first().map(|(m, _)| m.as_str()), Some("image/png"));
        for (name, _) in held_clipboard::text("") {
            let given: Vec<&[u8]> = shortcut.iter().filter(|(m, _)| *m == name).map(|(_, d)| &d[..]).collect();
            assert_eq!(given, [back.to_str().unwrap().as_bytes()], "the path as {name}");
        }
        let video = copied(&back, three, Kind::Recording).unwrap();
        assert!(!video.iter().any(|(m, _)| m == "image/png"), "a recording goes as its file alone");
        assert!(copied(&back, saved, Kind::Picture).is_err());
        let link = s.0.path().join("link.png");
        std::os::unix::fs::symlink(&back, &link).unwrap();
        assert!(copied(&link, three, Kind::Picture).is_err(), "a link isn't the file saved");
        let fifo = s.0.path().join("pipe.png");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(copied(&fifo, three, Kind::Picture).is_err(), "a pipe isn't waited on");
    }

    /// Screenshot and Tracker can delete two files of one name at once.
    /// Once restored, neither Undo can act on a later occupant of a slot.
    #[test]
    fn delete_never_takes_a_taken_place_in_the_trash() {
        let s = Scratch::new("taken");
        let other = s.0.path().join("other");
        fs::create_dir(&other).unwrap();
        let name = format!("{}.png", "é".repeat(125));
        let shot = s.0.path().join(&name);
        let sibling = other.join(&name);
        fs::write(&shot, b"mine").unwrap();
        fs::write(&sibling, b"theirs").unwrap();
        let trash = s.trash();
        let first = trash::move_to_trash_in(&trash, &sibling, &name, &sibling, || Ok(()), |from, to| rename_new(from, to).map_err(Moved::Nowhere)).unwrap();
        let mine = trash_saved(&shot, FileId::of(&shot).unwrap(), &trash).unwrap();
        assert_ne!(first, mine.at);
        assert_eq!(fs::read(&first).unwrap(), b"theirs");
        assert_eq!(fs::read(&mine.at).unwrap(), b"mine");
        assert_eq!(put_back(&mine).unwrap().0, shot);
        fs::write(&shot, b"new").unwrap();
        let replacement = trash_saved(&shot, FileId::of(&shot).unwrap(), &trash).unwrap();
        assert_eq!(replacement.at, mine.at);
        assert!(put_back(&mine).is_err());
        assert_eq!(fs::read(&replacement.at).unwrap(), b"new");
        assert_eq!(trash::put_back(&first).unwrap(), sibling);
    }

    /// Exercise the cross-volume path with two private folders on one
    /// disk. A new recording arrives while its predecessor is in transit.
    #[test]
    fn copying_to_the_trash_leaves_the_next_recording_and_its_permissions_alone() {
        let s = Scratch::new("copy");
        let recording = s.0.path().join("Screen Recording 1.mp4");
        fs::write(&recording, b"first recording").unwrap();
        fs::set_permissions(&recording, fs::Permissions::from_mode(0o600)).unwrap();
        let id = FileId::of(&recording).unwrap();
        let receipt = trash::move_to_trash_recorded(
            &s.trash(),
            &recording,
            &recording,
            || Ok(()),
            |path, to| {
                with_staged(path, id, |staged, file| {
                    File::create_new(path).unwrap().write_all(b"second recording").unwrap();
                    copy_across(staged, file, to)
                })
            },
        )
        .unwrap();
        assert_eq!(fs::read(&receipt.at).unwrap(), b"first recording");
        assert_eq!(fs::metadata(&receipt.at).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&recording).unwrap(), b"second recording");
        let (restored, new_id) = put_back(&receipt).unwrap();
        assert_ne!(restored, recording);
        assert!(new_id.still_at(&restored));
        assert_eq!(fs::read(&restored).unwrap(), b"first recording");
        assert_eq!(fs::read(&recording).unwrap(), b"second recording");
        assert_eq!(s.names().len(), 2);
    }

    #[test]
    fn a_copy_that_loses_its_place_restores_the_original_without_replacing_a_newer_recording() {
        let s = Scratch::new("copy-race");
        let recording = s.0.path().join("Screen Recording.mp4");
        let target = s.0.path().join("unrelated.mp4");
        fs::write(&recording, b"first").unwrap();
        fs::write(&target, b"unrelated").unwrap();
        let id = FileId::of(&recording).unwrap();
        let result = with_staged(&recording, id, |staged, file| {
            File::create_new(&recording).unwrap().write_all(b"second").unwrap();
            copy_across(staged, file, &target)
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&recording).unwrap(), b"second");
        assert_eq!(fs::read(s.0.path().join("Screen Recording 2.mp4")).unwrap(), b"first");
        assert_eq!(fs::read(&target).unwrap(), b"unrelated");
        assert_eq!(s.names().len(), 3);
    }

    /// What's kept is read past a line that isn't one (cut short by a crash, or not text), and the next save
    /// puts it right; past KEPT, those no longer there go first.
    #[test]
    fn what_screenshot_keeps_survives_a_damaged_line() {
        let s = Scratch::new("kept");
        let rec = s.record();
        let one = s.0.path().join("one.png");
        std::fs::write(&one, b"1").unwrap();
        let id1 = FileId::of(&one).unwrap();
        remember_in(&rec, &one, id1, Kind::Picture).unwrap();
        let mut text = std::fs::read(&rec.0).unwrap();
        text.extend_from_slice(b"\xff\xfe not text\n{\"path\":\"/cut");
        std::fs::write(&rec.0, &text).unwrap();
        let two = s.0.path().join("two.mp4");
        std::fs::write(&two, b"2").unwrap();
        let id2 = FileId::of(&two).unwrap();
        remember_in(&rec, &two, id2, Kind::Recording).unwrap();
        assert_eq!((kept(&rec.0, &one, id1), kept(&rec.0, &two, id2)), (Some(Kind::Picture), Some(Kind::Recording)));
        let written = std::fs::read_to_string(&rec.0).unwrap();
        assert_eq!(written.lines().count(), 2, "{written}");
        assert!(written.ends_with('\n'));
        assert_eq!(kept_now(&rec.0, &two), Some((id2, Kind::Recording)));
        assert!(posters_kept(&rec.0).contains(&poster_name(id2)));
        // The second file is gone. The third is on an unplugged drive.
        std::fs::remove_file(&two).unwrap();
        let disk = s.0.path().join("disk");
        let away = s.0.path().join("away");
        std::fs::create_dir(&disk).unwrap();
        let shot = disk.join("photo.png");
        std::fs::write(&shot, b"photo").unwrap();
        let receipt = FileId::of(&shot).unwrap();
        remember_in(&rec, &shot, receipt, Kind::Picture).unwrap();
        std::fs::rename(&disk, &away).unwrap();
        let gone = |i: usize| Kept { path: s.0.path().join(format!("gone{i}.png")), id: FileId(id1.0, i as u64, 0), kind: Kind::Picture };
        let mut rows = std::fs::read(&rec.0).unwrap();
        for i in 4..1000 {
            serde_json::to_writer(&mut rows, &gone(i)).unwrap();
            rows.push(b'\n');
        }
        std::fs::write(&rec.0, rows).unwrap();
        let save_missing = |i| {
            let row = gone(i);
            remember_in(&rec, &row.path, row.id, row.kind).unwrap();
        };
        save_missing(1000);
        assert_eq!(read_kept(&rec.0).unwrap().len(), 1000);
        save_missing(1001);
        assert_eq!(read_kept(&rec.0).unwrap().len(), 3);
        std::fs::rename(&away, &disk).unwrap();
        assert_eq!(kept_now(&rec.0, &shot), Some((receipt, Kind::Picture)));
        save_missing(1002);
        let last = s.0.path().join("last.png");
        std::fs::write(&last, b"3").unwrap();
        let id3 = FileId::of(&last).unwrap();
        remember_in(&rec, &last, id3, Kind::Picture).unwrap();
        let left: Vec<PathBuf> = read_kept(&rec.0).unwrap().into_iter().map(|k| k.path).collect();
        assert_eq!(left, [one, shot, gone(1001).path, gone(1002).path, last]);
    }

    /// A GIF's picture is the frame that shows the moment asked for (a recording's first frames may be
    /// blank), the last if it's over by then.
    #[test]
    fn a_gifs_picture_is_taken_a_moment_in() {
        let s = Scratch::new("gif");
        let path = s.0.path().join("rec.gif");
        {
            let mut enc = image::codecs::gif::GifEncoder::new(std::fs::File::create(&path).unwrap());
            for (shade, ms) in [(0u8, 300), (128, 300), (255, 300)] {
                let img = image::RgbaImage::from_pixel(4, 2, image::Rgba([shade, shade, shade, 255]));
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(ms, 1))).unwrap();
            }
        }
        let at = |s: f64| gif_frame(std::fs::File::open(&path).unwrap(), s).map(|f| f.get_pixel(0, 0).0[0]);
        assert_eq!((at(0.0), at(0.4), at(0.7), at(5.0)), (Some(0), Some(128), Some(255), Some(255)));
        // A GIF by what it holds (for one its recorder didn't say), whatever its name; a video isn't one.
        let opened = std::fs::File::open(&path).unwrap();
        assert!(gif_by_its_bytes(&opened));
        let video = s.0.path().join("rec.mp4");
        std::fs::write(&video, b"\0\0\0\x20ftypisom").unwrap();
        assert!(!gif_by_its_bytes(&std::fs::File::open(&video).unwrap()));
        // Reaching a later colour here would mean reading all those
        // frames, though the clock never advances.
        {
            let mut enc = image::codecs::gif::GifEncoder::new(std::fs::File::create(&path).unwrap());
            for shade in std::iter::repeat_n(0, 100).chain([255]) {
                let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([shade, shade, shade, 255]));
                enc.encode_frame(image::Frame::new(img)).unwrap();
            }
        }
        assert_eq!(at(1.0), Some(0));
        // A tiny frame can declare a much larger canvas.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[6..8].copy_from_slice(&u16::MAX.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        assert!(at(1.0).is_none());
    }

    /// What a notification says of a file is read from the file opened once, never through a link and never
    /// waited on: a pipe given a screenshot's name is no file (a note with nothing said, not a hang), and the
    /// picture's size is read from the file opened, whatever has its name since.
    #[test]
    fn what_a_note_says_is_read_from_the_file_as_opened() {
        let s = Scratch::new("opened");
        let fifo = s.0.path().join("screenshot9.png");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // Neither open can wait for a writer. Nobody ever opens the other end.
        const FIFO_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            tx.send((open_plain(&fifo).is_none(), open_saved(&fifo, FileId(1, 2, 3)).is_err())).unwrap();
        });
        assert_eq!(rx.recv_timeout(FIFO_HANG_GUARD).expect("opening a writerless FIFO hung"), (true, true));
        reader.join().unwrap();
        let shot = s.0.path().join("screenshot10.png");
        image::RgbaImage::from_pixel(8, 5, image::Rgba([1, 2, 3, 255])).save(&shot).unwrap();
        let opened = std::sync::Arc::new(open_saved(&shot, FileId::of(&shot).unwrap()).unwrap());
        std::fs::rename(&shot, s.0.path().join("moved.png")).unwrap();
        image::RgbaImage::from_pixel(30, 20, image::Rgba([1, 2, 3, 255])).save(&shot).unwrap();
        assert_eq!(dimensions_of(&opened), Some((8, 5)), "the size of what has its name since");
        let link = s.0.path().join("link.png");
        std::os::unix::fs::symlink(&shot, &link).unwrap();
        assert!(open_plain(&link).is_none(), "a link isn't a file of its own");
    }
}

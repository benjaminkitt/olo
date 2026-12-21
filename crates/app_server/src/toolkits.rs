//! Other toolkits' programs in a real session: what GTK 3, GTK 4,
//! libadwaita and Chrome read for their look, published from Olo's
//! palette (see `olo_theme::toolkit`). Qt reads it too, through its GTK 3
//! platform theme, which it takes because the session says it is GNOME
//! as well as Olo (`olo_xdg::CURRENT_DESKTOP`).
//!
//! - GSettings `org.gnome.desktop.interface` (through dconf, which GTK and
//!   the portals read): the colour scheme, the GTK theme (the look's,
//!   `toolkit::gtk_theme_name`), the accent, Olo's fonts hinted as the
//!   kit hints them, Olo's icons and pointer (`icon_theme.rs`,
//!   `xcursor.rs`; the pointer's size its theme's), and BeOS's
//!   close-left, zoom-right title buttons in
//!   `org.gnome.desktop.wm.preferences`.
//! - The look's GTK 3 themes, light and dark, in `~/.local/share/themes`
//!   (the old looks' are cleared away once GTK has the new name).
//! - GTK 4's user stylesheet `~/.config/gtk-4.0/gtk.css` imports Olo's
//!   colours from the runtime directory, where they are only while a
//!   Olo session runs (olo-session removes them at the end), so a
//!   GNOME session keeps its own look. It is written where the
//!   person's link to it leads, and left alone when it is anything but
//!   a regular file.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use olo_protocol::Appearance;
use olo_theme::{ThemeMode, toolkit};
use rustix::fs::{AtFlags, Mode, OFlags};
use tracing::{info, warn};

/// The stylesheet GTK 4 imports, while the session runs.
fn gtk4_runtime_css() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("olo").join("gtk-4.0.css"))
}

fn home_dir(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(fallback)))
}

/// The most of a stylesheet or a theme's index read back. Olo's are a
/// few kilobytes.
const TEXT_MOST: u64 = 1 << 20;

/// Write `text` to `path` (atomically, through a file of a new name)
/// unless it is there already. Only a regular file is read back, and one
/// of Olo's own files that is anything else (a FIFO, which would hold
/// the read for good) is written over.
fn put(path: &Path, text: &str) -> std::io::Result<()> {
    if olo_xdg::reference::read_text(path, TEXT_MOST).is_some_and(|t| t == text) {
        return Ok(());
    }
    olo_xdg::replace_file(path, text.as_bytes())
}

/// `gtk.css` with the import of `css` first (CSS wants imports before
/// anything else), keeping what the user wrote there.
fn with_import(existing: &str, css: &Path) -> Option<String> {
    let line = format!("@import url(\"file://{}\");", css.display());
    if existing.lines().any(|l| l.trim() == line) {
        return None;
    }
    Some(format!("/* Olo's colours while an Olo session runs (written by Olo). */\n{line}\n{existing}"))
}

/// The GTK themes for the look `a` has (its theme, as the person has
/// it): (name, palette), light then dark.
fn gtk_themes(a: &Appearance) -> [(String, olo_theme::Palette); 2] {
    let custom = a.custom_key();
    [ThemeMode::Light, ThemeMode::Dark].map(|m| (toolkit::gtk_theme_name(&a.look, &custom, m), a.palette_of(&a.look, m)))
}

/// The files: the look's GTK 3 themes, GTK 4's stylesheet and its import.
pub fn write_files(data: &Path, config: &Path, runtime_css: &Path, a: &Appearance) -> std::io::Result<()> {
    write_files_with(data, config, runtime_css, a, || ())
}

/// [`write_files`], with `meanwhile` run between reading the person's
/// stylesheet and writing it (a test's way in).
fn write_files_with(data: &Path, config: &Path, runtime_css: &Path, a: &Appearance, meanwhile: impl FnOnce()) -> std::io::Result<()> {
    let [light, dark] = gtk_themes(a);
    for (name, p) in [&light, &dark] {
        let dir = data.join("themes").join(name);
        put(&dir.join("index.theme"), &toolkit::gtk_index(name))?;
        put(&dir.join("gtk-3.0").join("gtk.css"), &toolkit::gtk3_css(p))?;
        put(&dir.join("gtk-4.0").join("gtk.css"), &toolkit::gtk4_theme_css(p))?;
    }
    put(runtime_css, &toolkit::gtk4_css(&light.1, &dark.1))?;
    let Some(css) = UsersCss::read(&config.join("gtk-4.0").join("gtk.css")) else { return Ok(()) };
    meanwhile();
    if let Some(text) = with_import(&css.text, runtime_css) {
        css.publish(&text)?;
    }
    Ok(())
}

/// The person's GTK 4 stylesheet as it was read: where it is written,
/// the folder it is written in, held open from the read, and what was
/// there, checked again just before it is written over
/// (`UsersCss::publish`).
struct UsersCss {
    /// The stylesheet's own path, and whether it was a link the person
    /// made (into a folder of their settings, say).
    path: PathBuf,
    linked: bool,
    /// Where it is written: the file a link led to, so the link stays,
    /// or `path` itself.
    target: PathBuf,
    /// The target's folder, held open, and the path it was opened by.
    /// Where that folder (`gtk-4.0`, and any above it) wasn't there: the
    /// deepest folder above it that was, and the names under that of the
    /// folders to make, outermost first.
    folder: Folder,
    at: PathBuf,
    missing: Vec<OsString>,
    /// The target's name in its folder, and the target as it was before
    /// it was read (none: nothing there).
    name: OsString,
    stamp: Option<Stamp>,
    text: String,
}

/// What tells a file changed: which file it is, its permissions and type,
/// its length, and when its text and its details last changed.
#[derive(PartialEq, Eq, Clone, Copy)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self { dev: m.dev(), ino: m.ino(), mode: m.mode(), len: m.len(), modified: (m.mtime(), m.mtime_nsec()), changed: (m.ctime(), m.ctime_nsec()) }
    }

    /// Whether it is a regular file's.
    fn regular(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }
}

/// A folder held open, and which folder it is (its device and inode).
struct Folder {
    fd: std::fs::File,
    id: (u64, u64),
}

impl Folder {
    /// The folder at `path`, following links. (Held by `O_PATH`, which
    /// needs no leave to list it: a folder the person may write in but
    /// not list is written in too.)
    fn open(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        Self::held(std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(path)?)
    }

    /// The folder `name` in it, never through a link.
    fn open_in(&self, name: &OsStr) -> io::Result<Self> {
        Self::held(rustix::fs::openat(&self.fd, name, OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?.into())
    }

    fn held(fd: std::fs::File) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let m = fd.metadata()?;
        Ok(Self { id: (m.dev(), m.ino()), fd })
    }

    /// The folder `dir`, held open, and the path it was opened by. Where
    /// it isn't there: the deepest folder above it that is, and the names
    /// under that of the folders to make, outermost first. A link on the
    /// way that leads nowhere is an error, so nothing is made where it
    /// leads.
    fn find(dir: &Path) -> io::Result<(Self, PathBuf, Vec<OsString>)> {
        let mut missing = Vec::new();
        let mut at = dir;
        loop {
            match Self::open(at) {
                Ok(folder) => {
                    missing.reverse();
                    return Ok((folder, at.to_path_buf(), missing));
                }
                Err(e) if e.kind() == ErrorKind::NotFound && std::fs::symlink_metadata(at).is_err_and(|e| e.kind() == ErrorKind::NotFound) => {
                    missing.push(at.file_name().ok_or(e)?.to_owned());
                    at = at.parent().ok_or(ErrorKind::NotFound)?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Whether `path`, followed as named, is still this folder.
    fn is_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == self.id)
    }

    /// `name` in it, held by an `O_PATH` fd (which opens nothing: a FIFO
    /// isn't woken, a device isn't started), and its stamp, a link's own
    /// if it is one (none: nothing there).
    fn pin(&self, name: &OsStr) -> io::Result<Option<(std::fs::File, Stamp)>> {
        match rustix::fs::openat(&self.fd, name, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
            Ok(fd) => {
                let pinned = std::fs::File::from(fd);
                let stamp = Stamp::of(&pinned.metadata()?);
                Ok(Some((pinned, stamp)))
            }
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The stamp of `name` in it (`pin`).
    fn stamp(&self, name: &OsStr) -> io::Result<Option<Stamp>> {
        Ok(self.pin(name)?.map(|(_, stamp)| stamp))
    }
}

/// The text of the file `pinned` holds (`Folder::pin`), if it is the
/// regular file `stamp` is of, up to `TEXT_MOST` long. It is opened for
/// reading through the pin, never by its name again, so whatever was put
/// at the name meanwhile is never opened, and nothing else is.
fn read_pinned(pinned: &std::fs::File, stamp: &Stamp) -> io::Result<String> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if !stamp.regular() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
    if Stamp::of(&file.metadata()?) != *stamp {
        return Err(io::Error::other("changed as it was read"));
    }
    let mut bytes = Vec::new();
    file.take(TEXT_MOST + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > TEXT_MOST {
        return Err(ErrorKind::FileTooLarge.into());
    }
    String::from_utf8(bytes).map_err(|e| io::Error::new(ErrorKind::InvalidData, e.utf8_error()))
}

impl UsersCss {
    /// The stylesheet at `path`, read. None leaves it alone, the reason
    /// logged: a link that leads nowhere, a folder that can't be opened,
    /// or a file that isn't a regular one or can't be read. Nothing there
    /// is an empty stylesheet only where `path` is no link.
    fn read(path: &Path) -> Option<Self> {
        Self::read_with(path, || ())
    }

    /// [`UsersCss::read`], with `pinned` run once the stylesheet is
    /// pinned and its stamp taken, before it is read (a test's way in).
    fn read_with(path: &Path, pinned: impl FnOnce()) -> Option<Self> {
        let left_alone = |why: &str, e: &dyn std::fmt::Display| warn!(path = %path.display(), "GTK 4's stylesheet left alone, {why}: {e}");
        let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
        let target = if linked { std::fs::canonicalize(path).inspect_err(|e| left_alone("its link leads nowhere", e)).ok()? } else { path.to_path_buf() };
        let name = target.file_name()?.to_owned();
        let (folder, at, missing) = Folder::find(target.parent()?).inspect_err(|e| left_alone("its folder can't be opened", e)).ok()?;
        let pin = if missing.is_empty() { folder.pin(&name).inspect_err(|e| left_alone("unread", e)).ok()? } else { None };
        pinned();
        let stamp = pin.as_ref().map(|(_, stamp)| *stamp);
        let text = match &pin {
            None if !linked => String::new(),
            None => {
                left_alone("its link leads nowhere", &"gone as it was read");
                return None;
            }
            Some((file, stamp)) => read_pinned(file, stamp).inspect_err(|e| left_alone("unread", e)).ok()?,
        };
        Some(Self { path: path.to_path_buf(), linked, target, folder, at, missing, name, stamp, text })
    }

    /// Whether it is still as it was read: its link leading to the same
    /// file (or still no link), its folder's path to the folder held, and
    /// the file in that folder unchanged (or still not there, or its
    /// folder still not made).
    fn unchanged(&self) -> bool {
        let linked = std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink());
        if linked != self.linked || (linked && !std::fs::canonicalize(&self.path).is_ok_and(|t| t == self.target)) || !self.folder.is_at(&self.at) {
            return false;
        }
        match self.missing.first() {
            Some(first) => self.folder.stamp(first).is_ok_and(|s| s.is_none()),
            None => self.folder.stamp(&self.name).is_ok_and(|now| now == self.stamp),
        }
    }

    /// Write `text` in its place, unless it changed since it was read:
    /// then it is left as it is, since the person or their settings
    /// changed it meanwhile. The folders that weren't there are made,
    /// and the text goes in a file of a new name in the folder held,
    /// which takes the old file's permissions (made readable by the
    /// person alone till then), then takes the stylesheet's name.
    fn publish(mut self, text: &str) -> io::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let changed = |css: &Self| info!(path = %css.path.display(), "GTK 4's stylesheet left alone, changed since it was read");
        if !self.unchanged() {
            changed(&self);
            return Ok(());
        }
        for name in std::mem::take(&mut self.missing) {
            match rustix::fs::mkdirat(&self.folder.fd, &name, Mode::from_raw_mode(0o777)) {
                Err(rustix::io::Errno::EXIST) => {
                    changed(&self);
                    return Ok(());
                }
                made => made?,
            }
            self.folder = self.folder.open_in(&name)?;
            self.at.push(&name);
        }
        let mode = Mode::from_raw_mode(if self.stamp.is_some() { 0o600 } else { 0o666 });
        let create = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        for _ in 0..100 {
            let temporary = format!(".olo-gtk-{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            let mut file = match rustix::fs::openat(&self.folder.fd, temporary.as_str(), create, mode) {
                Ok(fd) => std::fs::File::from(fd),
                Err(rustix::io::Errno::EXIST) => continue,
                Err(e) => return Err(e.into()),
            };
            let written = file.write_all(text.as_bytes()).and_then(|()| self.stamp.map_or(Ok(()), |s| file.set_permissions(std::fs::Permissions::from_mode(s.mode & 0o777))));
            drop(file);
            let replaced = written.and_then(|()| {
                if self.unchanged() { rustix::fs::renameat(&self.folder.fd, temporary.as_str(), &self.folder.fd, &self.name).map(|()| true).map_err(io::Error::from) } else { Ok(false) }
            });
            if !matches!(replaced, Ok(true)) {
                let _ = rustix::fs::unlinkat(&self.folder.fd, temporary.as_str(), AtFlags::empty());
            }
            if !replaced? {
                changed(&self);
            }
            return Ok(());
        }
        Err(ErrorKind::AlreadyExists.into())
    }
}

/// Clear away the GTK themes Olo wrote for other looks (known by their
/// `index.theme`; the `Olo` and `Olo-dark` of before too).
pub fn clear_old_themes(data: &Path, a: &Appearance) {
    let keep = gtk_themes(a).map(|(n, _)| n);
    let Ok(dir) = std::fs::read_dir(data.join("themes")) else { return };
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = name == "Olo" || name.starts_with(toolkit::GTK_THEME_PREFIX);
        if ours && !keep.contains(&name) && olo_xdg::reference::read_text(&entry.path().join("index.theme"), TEXT_MOST).is_some_and(|t| t.contains(toolkit::GTK_INDEX_COMMENT)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Publish the look `a` has, in the mode in effect: its theme as the
/// person has it (their colours, their icon set). Off the compositor
/// thread (dconf and the files can be slow), one at a time, the latest
/// asked for: a colour dragged in Customize asks many times a second, and
/// two at once would each clear the other's themes away.
pub fn publish(a: Appearance) {
    use std::sync::{Condvar, Mutex, OnceLock};
    static NEXT: Mutex<Option<(Appearance, std::sync::Arc<crate::cursor::Look>)>> = Mutex::new(None);
    static ASKED: Condvar = Condvar::new();
    static WORKER: OnceLock<()> = OnceLock::new();
    *NEXT.lock().unwrap_or_else(|e| e.into_inner()) = Some((a, crate::cursor::current_look()));
    ASKED.notify_one();
    // (Asleep until asked: it costs nothing between.)
    WORKER.get_or_init(|| {
        let made = std::thread::Builder::new().name("toolkits".into()).spawn(|| {
            loop {
                let mut next = NEXT.lock().unwrap_or_else(|e| e.into_inner());
                let (a, look) = loop {
                    match next.take() {
                        Some(a) => break a,
                        None => next = ASKED.wait(next).unwrap_or_else(|e| e.into_inner()),
                    }
                };
                drop(next);
                publish_now(&a, &look);
            }
        });
        if let Err(e) = made {
            warn!("no thread to tell other toolkits the look: {e}");
        }
    });
}

fn publish_now(a: &Appearance, pointer: &crate::cursor::Look) {
    {
        let dirs = (home_dir("XDG_DATA_HOME", ".local/share"), home_dir("XDG_CONFIG_HOME", ".config"), gtk4_runtime_css());
        if let (Some(data), Some(config), Some(css)) = &dirs
            && let Err(e) = write_files(data, config, css, a)
        {
            warn!("could not write the GTK themes: {e}");
        }
        // Olo's icons in the look's icon set, and its pointer for
        // programs that draw their own (icon_theme.rs, xcursor.rs).
        if let Some(data) = &dirs.0
            && let Err(e) = crate::icon_theme::write(&data.join("icons"), a.icons(), pointer)
        {
            warn!("could not write the icon theme: {e}");
        }
        // (The same olo-portal serves through the portal's Settings.)
        let settings = toolkit::desktop_settings(&a.look, &a.custom_key(), a.effective_theme, crate::icon_theme::THEME, olo_xdg::cursors::size_of(a.pointer()));
        let paths: Vec<String> = settings.iter().map(|s| s.path()).collect();
        use olo_system::dconf::Setting::{Int, Str};
        let keys: Vec<(&str, olo_system::dconf::Setting<'_>)> = settings
            .iter()
            .zip(&paths)
            .map(|(s, p)| {
                (
                    p.as_str(),
                    match &s.value {
                        toolkit::DesktopValue::Str(v) => Str(v.as_str()),
                        toolkit::DesktopValue::Int(v) => Int(*v),
                    },
                )
            })
            .collect();
        match olo_system::dconf::set(&keys) {
            Ok(()) => {
                if let Some(data) = &dirs.0 {
                    clear_old_themes(data, a);
                }
            }
            Err(e) => warn!("could not set the toolkit settings: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn files_keep_the_users_css() {
        let dir = std::env::temp_dir().join(format!("olo-toolkits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (data, config, css) = (dir.join("data"), dir.join("config"), dir.join("run/olo/gtk-4.0.css"));
        std::fs::create_dir_all(config.join("gtk-4.0")).unwrap();
        std::fs::write(config.join("gtk-4.0/gtk.css"), "label { color: red; }\n").unwrap();
        // An old look's theme, and someone else's that looks like Olo's.
        for (name, index) in
            [("Olo-dark", toolkit::gtk_index("Olo-dark")), ("Olo-enamel-beos", toolkit::gtk_index("x")), ("Olo-platinum-beos-dark", toolkit::gtk_index("x")), ("Olo-mine", "[Desktop Entry]\n".into())]
        {
            std::fs::create_dir_all(data.join("themes").join(name)).unwrap();
            std::fs::write(data.join("themes").join(name).join("index.theme"), index).unwrap();
        }
        let look = Appearance { look: "beos".into(), ..Appearance::default() };
        write_files(&data, &config, &css, &look).unwrap();
        write_files(&data, &config, &css, &look).unwrap();
        let user = std::fs::read_to_string(config.join("gtk-4.0/gtk.css")).unwrap();
        assert_eq!(user.matches("@import").count(), 1, "{user}");
        assert!(user.lines().nth(1).unwrap().starts_with("@import") && user.ends_with("label { color: red; }\n"));
        assert!(data.join("themes/Olo-beos-dark/gtk-3.0/gtk.css").exists() && css.exists());
        let g3 = std::fs::read_to_string(data.join("themes/Olo-beos-dark/gtk-3.0/gtk.css")).unwrap();
        assert!(g3.contains("@define-color theme_bg_color #2b2b2b;"), "BeOS's dark panel");
        clear_old_themes(&data, &look);
        let left = |data: &Path| {
            let mut left: Vec<String> = std::fs::read_dir(data.join("themes")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            left.sort();
            left
        };
        assert_eq!(left(&data), ["Olo-beos", "Olo-beos-dark", "Olo-mine"]);
        // The person changes a colour of the theme: themes of another
        // name, with it, and the theme's own cleared away.
        let mut mine = look.clone();
        mine.custom.entry("beos".into()).or_default().dark.insert("panel".into(), "#202840".into());
        let key = mine.custom_key();
        write_files(&data, &config, &css, &mine).unwrap();
        clear_old_themes(&data, &mine);
        assert_eq!(left(&data), [format!("Olo-beos-{key}"), format!("Olo-beos-{key}-dark"), "Olo-mine".to_owned()]);
        let g3 = std::fs::read_to_string(data.join(format!("themes/Olo-beos-{key}-dark/gtk-3.0/gtk.css"))).unwrap();
        assert!(g3.contains("@define-color theme_bg_color #202840;"), "the panel as the person has it");
        // A home with no settings folder yet: the stylesheet is made, and
        // its folders.
        let fresh = dir.join("fresh");
        write_files(&data, &fresh, &css, &look).unwrap();
        assert!(std::fs::read_to_string(fresh.join("gtk-4.0/gtk.css")).is_ok_and(|t| t.contains("@import")), "no stylesheet made in a home with no settings folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `write_files` in a thread, with a hang guard. If it hangs, a writer
    /// is opened on each of `fifos`, so a read waiting on one ends.
    fn written(data: &Path, config: &Path, css: &Path, a: &Appearance, fifos: &[&Path]) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let (data, config, css, a) = (data.to_path_buf(), config.to_path_buf(), css.to_path_buf(), a.clone());
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(write_files(&data, &config, &css, &a)));
        // (Only a broken write waits this long.)
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let result = result.recv_timeout(HANG_GUARD);
        if result.is_err() {
            for fifo in fifos {
                drop(std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(fifo));
            }
        }
        result.expect("hit the hang guard waiting for the GTK themes' write past a FIFO")
    }

    fn fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn is_fifo(path: &Path) -> bool {
        use std::os::unix::fs::FileTypeExt as _;
        std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_fifo())
    }

    /// The person's stylesheet, changed between Olo's read of it and its
    /// write, is left as they changed it: its file replaced, their link
    /// pointed at another file, a stylesheet made where there was none,
    /// its folder (a link to a profile) pointed at another profile, or the
    /// folder their link leads into moved away.
    #[test]
    fn a_stylesheet_changed_meanwhile_is_left_as_changed() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (data, config, css) = (dir.join("data"), dir.join("config"), dir.join("run/olo/gtk-4.0.css"));
        let look = Appearance { look: "beos".into(), ..Appearance::default() };
        let user = config.join("gtk-4.0/gtk.css");
        let (a, b) = (dir.join("dotfiles/a.css"), dir.join("dotfiles/b.css"));
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&b, "b\n").unwrap();
        std::os::unix::fs::symlink(&a, &user).unwrap();
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();

        // The file it leads to replaced, by a settings manager say.
        write_files_with(&data, &config, &css, &look, || {
            std::fs::write(dir.join("dotfiles/new.css"), "edited\n").unwrap();
            std::fs::rename(dir.join("dotfiles/new.css"), &a).unwrap();
        })
        .unwrap();
        assert_eq!(read(&a), "edited\n", "the stylesheet replaced meanwhile was written over");

        // Their link pointed at another file.
        write_files_with(&data, &config, &css, &look, || {
            std::fs::remove_file(&user).unwrap();
            std::os::unix::fs::symlink(&b, &user).unwrap();
        })
        .unwrap();
        assert_eq!((read(&a).as_str(), read(&b).as_str()), ("edited\n", "b\n"), "a stylesheet was written after the link was pointed elsewhere");

        // A stylesheet made where there was none.
        std::fs::remove_file(&user).unwrap();
        write_files_with(&data, &config, &css, &look, || std::fs::write(&user, "mine\n").unwrap()).unwrap();
        assert_eq!(read(&user), "mine\n", "the stylesheet made meanwhile was written over");

        // Its folder a link to one profile, with no stylesheet in it,
        // pointed at another.
        let profiles = config.join("profiles");
        let (one, two) = (profiles.join("one"), profiles.join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let linked = dir.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&one, linked.join("gtk-4.0")).unwrap();
        write_files_with(&data, &linked, &css, &look, || {
            std::fs::remove_file(linked.join("gtk-4.0")).unwrap();
            std::os::unix::fs::symlink(&two, linked.join("gtk-4.0")).unwrap();
        })
        .unwrap();
        assert!(!one.join("gtk.css").exists() && !two.join("gtk.css").exists(), "a stylesheet was made after its folder was pointed at another profile");

        // The folder their link leads into moved away.
        let (kept, moved) = (dir.join("kept"), dir.join("moved"));
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("gtk.css"), "kept\n").unwrap();
        std::fs::remove_file(&user).unwrap();
        std::os::unix::fs::symlink(kept.join("gtk.css"), &user).unwrap();
        write_files_with(&data, &config, &css, &look, || std::fs::rename(&kept, &moved).unwrap()).unwrap();
        assert!(!kept.exists(), "the folder moved away was made again");
        let left: Vec<_> = std::fs::read_dir(&moved).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!((read(&moved.join("gtk.css")).as_str(), left.len()), ("kept\n", 1), "the stylesheet moved away was changed, or a file was left beside it");
    }

    /// The person's stylesheet replaced by a FIFO just after Olo took its
    /// stamp is never opened, so nothing waiting to write to the FIFO is
    /// woken. (inotify queues `IN_OPEN` inside the open, before it
    /// returns; Olo's own `O_PATH` opens give none.)
    #[test]
    fn a_stylesheet_turned_fifo_as_it_is_read_is_never_opened() {
        use std::io::Read as _;
        use std::os::fd::FromRawFd as _;
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let user = scratch.path().join("gtk-4.0/gtk.css");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&user, "a\n").unwrap();
        let watch = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(watch >= 0, "no inotify");
        let mut watch = unsafe { std::fs::File::from_raw_fd(watch) };
        let _ = UsersCss::read_with(&user, || {
            std::fs::remove_file(&user).unwrap();
            fifo(&user);
            let name = std::ffi::CString::new(user.as_os_str().as_bytes()).unwrap();
            assert!(unsafe { libc::inotify_add_watch(std::os::fd::AsRawFd::as_raw_fd(&watch), name.as_ptr(), libc::IN_OPEN) } >= 0, "no watch on the FIFO");
        });
        let mut events = [0; 1024];
        assert!(matches!(watch.read(&mut events), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "the FIFO that replaced the stylesheet as it was read was opened");
    }

    /// What isn't a regular file holds the themes' write up no more. A
    /// FIFO where one of Olo's own files goes is replaced; one where the
    /// person's stylesheet is, or where their link to it leads, is left
    /// alone. Their link stays a link, the import written where it
    /// leads, and a link at the name Olo once wrote through first leads
    /// nowhere it writes.
    #[test]
    fn files_leave_the_users_fifos_and_links_alone() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (data, config, css) = (dir.join("data"), dir.join("config"), dir.join("run/olo/gtk-4.0.css"));
        let look = Appearance { look: "beos".into(), ..Appearance::default() };
        let [(light, _), _] = gtk_themes(&look);
        let ours = data.join("themes").join(&light).join("gtk-3.0/gtk.css");
        let user = config.join("gtk-4.0/gtk.css");
        fifo(&ours);
        fifo(&user);
        written(&data, &config, &css, &look, &[&ours, &user]).unwrap();
        assert!(std::fs::symlink_metadata(&ours).unwrap().is_file(), "Olo's theme file is still a FIFO");
        assert!(is_fifo(&user), "the person's FIFO was written over");

        // Their stylesheet a link into a folder of their own settings,
        // readable by them alone.
        let mine = dir.join("dotfiles/gtk.css");
        std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
        std::fs::write(&mine, "label { color: red; }\n").unwrap();
        std::fs::set_permissions(&mine, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&user).unwrap();
        std::os::unix::fs::symlink(&mine, &user).unwrap();
        written(&data, &config, &css, &look, &[]).unwrap();
        assert_eq!(std::fs::read_link(&user).ok().as_deref(), Some(mine.as_path()), "the person's link isn't a link to their stylesheet any more");
        let text = std::fs::read_to_string(&mine).unwrap();
        assert!(text.lines().nth(1).is_some_and(|l| l.starts_with("@import")) && text.ends_with("label { color: red; }\n"), "{text}");
        assert_eq!(mode(&mine), 0o600, "the person's stylesheet is readable by others once the import is written");

        // Where the link leads, a FIFO.
        std::fs::remove_file(&mine).unwrap();
        fifo(&mine);
        written(&data, &config, &css, &look, &[&mine]).unwrap();
        assert!(is_fifo(&mine) && std::fs::read_link(&user).is_ok(), "the FIFO the person's link leads to was written over");

        // A link at the name a theme file was once written to first.
        let other = dir.join("other.css");
        std::fs::write(&other, "kept\n").unwrap();
        std::fs::remove_file(&ours).unwrap();
        std::os::unix::fs::symlink(&other, ours.with_extension("olo-tmp")).unwrap();
        written(&data, &config, &css, &look, &[]).unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "kept\n", "the theme was written through a link");
        assert!(std::fs::symlink_metadata(&ours).unwrap().is_file(), "Olo's theme file wasn't written");
    }
}

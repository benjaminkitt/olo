//! Olo's icons and pointer for other programs: a freedesktop icon theme,
//! "Olo" (`~/.local/share/icons/Olo`), that GTK, Qt (through its GTK
//! platform theme) and anything reading `icon-theme` take their folder,
//! file-kind, device and application icons from, in the look in use, and
//! the rest from Adwaita and hicolor, which it inherits. Its pictures are
//! Olo's own drawings rendered at each size as Olo shows them, in the
//! look's colours (`olo_xdg::render_own_icon`), written as PNGs: other
//! programs' renderers don't know a drawing's sizes' classes, and would
//! show its large detail and its small stand-ins at once. Made again when
//! the look or a drawing changes (on `toolkits::publish`'s thread, never
//! the compositor's). The theme's `cursors` are `xcursor.rs`'s.

use std::{io, path::Path};

/// The theme's name (the cursors' too).
pub const THEME: &str = olo_xdg::CURSOR_THEME;

/// Freedesktop icon names, the context they go in, and Olo's icon for
/// each.
const ICONS: &[(&str, &str, &str)] = &[
    // Places.
    ("folder", "places", "folder"),
    ("folder-open", "places", "folder-open"),
    ("inode-directory", "places", "folder"),
    ("user-home", "places", "home"),
    ("user-desktop", "places", "desktop"),
    ("user-trash", "places", "trash-empty"),
    ("user-trash-full", "places", "trash-full"),
    ("network-workgroup", "places", "network"),
    ("folder-remote", "places", "network"),
    ("start-here", "places", "olo"),
    // Kinds of file.
    ("text-x-generic", "mimetypes", "text"),
    ("text-x-script", "mimetypes", "text"),
    ("image-x-generic", "mimetypes", "image"),
    ("audio-x-generic", "mimetypes", "audio"),
    ("video-x-generic", "mimetypes", "video"),
    ("package-x-generic", "mimetypes", "archive"),
    ("application-x-archive", "mimetypes", "archive"),
    ("application-zip", "mimetypes", "archive"),
    ("application-pdf", "mimetypes", "pdf"),
    ("application-x-executable", "mimetypes", "executable"),
    ("application-x-generic", "mimetypes", "document"),
    ("x-office-document", "mimetypes", "word-document"),
    ("x-office-spreadsheet", "mimetypes", "spreadsheet"),
    ("x-office-presentation", "mimetypes", "presentation"),
    ("font-x-generic", "mimetypes", "font"),
    ("unknown", "mimetypes", "document"),
    // Devices.
    ("drive-harddisk", "devices", "disk"),
    ("drive-removable-media", "devices", "usb"),
    ("media-removable", "devices", "usb"),
    ("computer", "devices", "system"),
    ("input-keyboard", "devices", "keyboard"),
    ("input-touchpad", "devices", "touchpad"),
    ("camera-web", "devices", "camera"),
    ("camera-photo", "devices", "camera"),
    ("audio-input-microphone", "devices", "microphone"),
    ("printer", "devices", "printer"),
    ("network-wired", "devices", "network"),
    ("bluetooth", "devices", "bluetooth"),
    ("video-display", "devices", "display"),
    // Applications and their kinds.
    ("utilities-terminal", "apps", "terminal"),
    ("system-file-manager", "apps", "tracker"),
    ("accessories-text-editor", "apps", "styled-edit"),
    ("accessories-calculator", "apps", "calculator"),
    ("accessories-screenshot", "apps", "screenshot"),
    ("utilities-system-monitor", "apps", "activity"),
    ("preferences-system", "apps", "preferences"),
    ("preferences-desktop-theme", "apps", "themes"),
    ("preferences-desktop-wallpaper", "apps", "backgrounds"),
    ("preferences-desktop-screensaver", "apps", "screensaver"),
    ("preferences-desktop-keyboard", "apps", "keyboard"),
    ("preferences-desktop-display", "apps", "display"),
    ("preferences-system-notifications", "apps", "notifications"),
    ("preferences-system-network", "apps", "network-prefs"),
    ("system-software-update", "apps", "software-update"),
    ("web-browser", "apps", "browser"),
    ("google-chrome", "apps", "google-chrome"),
    ("slack", "apps", "slack"),
    ("image-viewer", "apps", "show-image"),
    ("multimedia-player", "apps", "multimedia"),
    ("help-about", "apps", "about"),
    ("applications-accessories", "apps", "accessories"),
    ("applications-development", "apps", "development"),
    ("applications-games", "apps", "games"),
    ("applications-internet", "apps", "internet"),
    ("applications-multimedia", "apps", "multimedia"),
    ("applications-office", "apps", "office"),
    ("applications-system", "apps", "system"),
    ("applications-other", "apps", "other-applications"),
    // Alerts and the session.
    ("dialog-warning", "status", "warning"),
    ("dialog-information", "status", "info"),
    ("security-high", "status", "security"),
    ("system-shutdown", "actions", "shut-down"),
    ("system-reboot", "actions", "restart"),
    ("system-log-out", "actions", "log-out"),
    ("system-lock-screen", "actions", "lock-screen"),
];

/// The longest `index.theme` read, far more than the theme's own few
/// kilobytes. A longer one is written again.
const INDEX_MOST: u64 = 1 << 20;

const CONTEXTS: [(&str, &str); 6] = [("places", "Places"), ("mimetypes", "MimeTypes"), ("devices", "Devices"), ("apps", "Applications"), ("status", "Status"), ("actions", "Actions")];

/// A set of icons published at the same sizes.
struct Pictures<'a> {
    sizes: &'a [u32],
    contexts: &'a [(&'a str, &'a str)],
    names: &'a [(&'a str, &'a str, &'a str)],
}

/// The theme's `index.theme` for look `look` and pointer `pointer`
/// (`Appearance::pointer`): every size and context, and what it was
/// written from (the look, Olo's data folder, the drawings as they are,
/// the cursors' version and theme: it is written again only when one
/// changes).
fn index(look: &str, cursors: &str, pictures: &[Pictures<'_>]) -> String {
    let mut dirs = Vec::new();
    let mut sections = String::new();
    for set in pictures {
        for px in set.sizes {
            for (c, context) in set.contexts {
                dirs.push(format!("{px}x{px}/{c}"));
                sections.push_str(&format!("\n[{px}x{px}/{c}]\nSize={px}\nContext={context}\nType=Fixed\n"));
            }
        }
    }
    // (Where Olo's pictures are, too: an install elsewhere is linked to
    // afresh.)
    let from = olo_xdg::data_dirs().first().map(|d| d.display().to_string()).unwrap_or_default();
    let drawn = olo_xdg::own_icons_stamp(look, pictures.iter().flat_map(|set| set.names).map(|(_, _, ours)| *ours));
    format!(
        "[Icon Theme]\nName={THEME}\nComment=Olo's icons and pointer, written by Olo\nInherits=Adwaita,hicolor\nDirectories={}\nX-Olo-Look={look}\nX-Olo-Data={from}\nX-Olo-Drawn={drawn:x}\nX-Olo-Cursors={cursors}\n{sections}",
        dirs.join(",")
    )
}

/// The cursor files chosen for this revision of a theme. A theme can
/// gain or lose a cursor without changing its name.
fn cursors_stamp(pointer: &crate::cursor::Look) -> String {
    use std::{
        hash::{DefaultHasher, Hash as _, Hasher as _},
        str::FromStr as _,
    };

    let version = crate::xcursor::VERSION;
    if pointer.theme.is_empty() {
        return version.to_string();
    }
    let mut stored = DefaultHasher::new();
    pointer.theme.hash(&mut stored);
    for name in crate::cursor::NAMES {
        if let Ok(icon) = smithay::input::pointer::CursorIcon::from_str(name) {
            pointer.file(icon).hash(&mut stored);
        }
    }
    format!("{version} {:016x}", stored.finish())
}

/// Write the theme under `icons` (`~/.local/share/icons`) for look
/// `look` and pointer `pointer`, unless it is there as it would be.
pub fn write(icons: &Path, look: &str, pointer: &crate::cursor::Look) -> io::Result<()> {
    let all = Pictures { sizes: olo_xdg::ICON_SIZES, contexts: &CONTEXTS, names: ICONS };
    write_theme(icons, look, pointer, &[all], crate::xcursor::write_cursors)
}

fn write_theme(icons: &Path, look: &str, pointer: &crate::cursor::Look, pictures: &[Pictures<'_>], write_cursors: impl FnOnce(&Path, &crate::cursor::Look) -> io::Result<()>) -> io::Result<()> {
    let dir = icons.join(THEME);
    std::fs::create_dir_all(icons)?;
    generated_dir(&dir)?;
    let index_path = dir.join("index.theme");
    let stamp = cursors_stamp(pointer);
    let text = index(look, &stamp, pictures);
    // (Only a regular file is read. A FIFO there would hold the toolkits'
    // thread, and no look would be published after it. Anything else
    // counts as no index, and the theme is written again in its place.)
    let before = olo_xdg::reference::read_text(&index_path, INDEX_MOST).unwrap_or_default();
    if before == text {
        return Ok(());
    }
    // The cursors only when they changed (they take drawing).
    let cursors = format!("X-Olo-Cursors={stamp}\n");
    if !before.contains(&cursors) || !dir.join("cursors").is_dir() {
        write_cursors(&dir.join("cursors"), pointer)?;
    }
    for set in pictures {
        for px in set.sizes {
            let size = dir.join(format!("{px}x{px}"));
            generated_dir(&size)?;
            for (context, _) in set.contexts {
                generated_dir(&size.join(context))?;
            }
            // (One of Olo's icons goes by several names: rendered once.)
            let mut rendered: std::collections::HashMap<&str, Option<Vec<u8>>> = std::collections::HashMap::new();
            for (name, context, ours) in set.names {
                let file = size.join(context).join(format!("{name}.png"));
                match rendered.entry(ours).or_insert_with(|| olo_xdg::render_own_icon(look, ours, *px).and_then(|img| img.to_png())) {
                    Some(png) => olo_xdg::replace_file(&file, png)?,
                    None => {
                        let _ = std::fs::remove_file(&file);
                    }
                }
            }
        }
    }
    // Last, so a theme half written is written again.
    olo_xdg::replace_file(&index_path, text.as_bytes())
}

/// A generated directory can hold copies and links to individual icons.
pub(super) fn generated_dir(dir: &Path) -> io::Result<()> {
    match std::fs::create_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.symlink_metadata().is_ok_and(|m| m.is_dir()) => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_is_olos() {
        // Each names an icon Olo has drawn.
        for (name, context, ours) in ICONS {
            assert!(CONTEXTS.iter().any(|(c, _)| c == context), "{name}: no context {context}");
            assert!(olo_xdg::own_icon(olo_xdg::themes::CLASSIC, ours).is_some(), "{name}: Olo has no {ours}");
        }
    }

    // Use the same writer for the two cursors these tests inspect.
    // xcursor's own tests cover the full set and its aliases.
    fn sample_cursors(dir: &Path, pointer: &crate::cursor::Look) -> io::Result<()> {
        crate::xcursor::write_named_cursors(dir, pointer, &["default", "text"]).map(|_| ())
    }

    // The cursor and FIFO tests need the index and cursor files only.
    fn publish_pointer(icons: &Path, pointer: &crate::cursor::Look) -> io::Result<()> {
        write_theme(icons, olo_xdg::themes::CLASSIC, pointer, &[], sample_cursors)
    }

    fn write_sample(icons: &Path, look: &str) -> io::Result<()> {
        // Publish the two files checked below, using the same
        // names, drawings and directory descriptions as the full theme.
        fn picture(name: &str, sizes: &'static [u32]) -> Pictures<'static> {
            assert!(sizes.iter().all(|size| olo_xdg::ICON_SIZES.contains(size)), "missing icon size in {sizes:?}");
            let icon = ICONS.iter().find(|icon| icon.0 == name).unwrap();
            let context = CONTEXTS.iter().find(|c| c.0 == icon.1).unwrap();
            Pictures { sizes, contexts: std::slice::from_ref(context), names: std::slice::from_ref(icon) }
        }
        let pictures = [picture("folder", &[48]), picture("utilities-terminal", &[256])];
        write_theme(icons, look, &crate::cursor::Look::default(), &pictures, sample_cursors)
    }

    #[test]
    fn the_published_theme_keeps_working_when_a_cursor_disappears() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let installed = root.join("Cedar/cursors");
        std::fs::create_dir_all(&installed).unwrap();
        let theme_dirs = [root.to_path_buf()];
        let load = || crate::cursor::Look::load_from(&theme_dirs, "Cedar");
        let fallback = crate::xcursor::file(crate::cursor::Shape::IBeam);
        std::fs::write(installed.join("default"), crate::xcursor::file(crate::cursor::Shape::SystemDefault)).unwrap();
        std::fs::write(installed.join("text"), &fallback).unwrap();
        let text = root.join("Olo/cursors/text");

        publish_pointer(root, &load()).unwrap();
        assert_eq!(std::fs::read_link(&text).unwrap(), installed.join("text"));

        std::fs::remove_file(installed.join("text")).unwrap();
        publish_pointer(root, &load()).unwrap();
        assert_eq!(std::fs::read(&text).unwrap(), fallback);
        assert!(!text.is_symlink());
        assert_eq!(std::fs::read_link(root.join("Olo/cursors/default")).unwrap(), installed.join("default"));
    }

    #[test]
    fn fifos_where_the_theme_goes_hold_no_write() {
        use std::os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _};
        // A FIFO where the index or a cursor goes is written over and
        // never read. Read, it waited for a writer that never came and
        // held the toolkits' thread.
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_path_buf();
        let index = dir.join(THEME).join("index.theme");
        let cursor = dir.join(THEME).join("cursors/default");
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        for fifo in [&index, &cursor] {
            let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        }
        let (done, written) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(publish_pointer(&dir, &crate::cursor::Look::default()).map_err(|e| e.to_string())));
        // (Only a broken write waits this long.)
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let result = written.recv_timeout(HANG_GUARD);
        if result.is_err() {
            // (A writer for each, so a read waiting on one ends.)
            for fifo in [&index, &cursor] {
                drop(std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(fifo));
            }
        }
        result.expect("hit the hang guard waiting for the theme's write past a FIFO").unwrap();
        for file in [&index, &cursor] {
            assert!(std::fs::symlink_metadata(file).unwrap().is_file(), "{} isn't a file", file.display());
        }
    }

    #[test]
    fn writes_the_theme_for_the_look() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let theme = dir.join(THEME);
        // What was there was a link to one of Olo's pictures: replaced,
        // and what it pointed at left as it is.
        let old = dir.join("old-folder.png");
        std::fs::create_dir_all(theme.join("48x48/places")).unwrap();
        std::fs::write(&old, "a picture").unwrap();
        std::os::unix::fs::symlink(&old, theme.join("48x48/places/folder.png")).unwrap();
        std::os::unix::fs::symlink(&old, theme.join("index.new")).unwrap();
        write_sample(dir, olo_xdg::themes::CLASSIC).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "a picture");
        // (A file named as the index's draft once was belongs to someone
        // else, and is left where it is.)
        assert!(theme.join("index.new").is_symlink(), "the link by the draft's old name was removed");
        let index = std::fs::read_to_string(theme.join("index.theme")).unwrap();
        assert!(index.contains("Inherits=Adwaita,hicolor") && index.contains("\n[48x48/places]\nSize=48\nContext=Places\nType=Fixed\n"));
        // A picture of its size, drawn by Olo: a PNG, 48 pixels a side.
        let file = theme.join("48x48/places/folder.png");
        assert!(!file.is_symlink());
        let classic = std::fs::read(&file).unwrap();
        let folder = olo_xdg::decode_png(&file).unwrap();
        assert_eq!((folder.width, folder.height), (48, 48));
        assert!(theme.join("256x256/apps/utilities-terminal.png").is_file());
        assert!(theme.join("cursors/default").is_file());
        // As it would be: left alone.
        let written = std::fs::metadata(&file).unwrap().modified().unwrap();
        write_sample(dir, olo_xdg::themes::CLASSIC).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), written);
        // Another look: the same drawings in its colours.
        let other = olo_xdg::themes::ICON_SETS.iter().find(|t| t.id != olo_xdg::themes::CLASSIC).unwrap().id;
        write_sample(dir, other).unwrap();
        assert!(std::fs::read_to_string(theme.join("index.theme")).unwrap().contains(&format!("X-Olo-Look={other}\n")));
        assert_ne!(std::fs::read(&file).unwrap(), classic, "{other}'s folder is the classic one");
        // A directory from another theme cannot become a destination.
        let outside = dir.join("other-theme");
        std::fs::create_dir(&outside).unwrap();
        let size = theme.join("48x48");
        std::fs::rename(&size, dir.join("old-size")).unwrap();
        std::os::unix::fs::symlink(&outside, &size).unwrap();
        assert!(write_sample(dir, olo_xdg::themes::CLASSIC).is_err());
        assert_eq!(std::fs::read_dir(outside).unwrap().count(), 0);
    }
}

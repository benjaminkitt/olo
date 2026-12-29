//! `org.freedesktop.FileManager1`: how other programs ask the desktop's
//! file manager to show something (Chrome's Show in folder, Electron's
//! `shell.showItemInFolder`, GTK's and Qt's "open containing folder").
//! The session's Tracker (the desktop's) serves it, taking the name from
//! whatever file manager had it, and each call is an Open in Tracker
//! (`--reveal`): a file selected in its folder's window, a folder in its
//! own.

use std::path::PathBuf;

pub const NAME: &str = "org.freedesktop.FileManager1";
const PATH: &str = "/org/freedesktop/FileManager1";

struct FileManager {
    reveal: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
}

/// Each argument names one local file. Skip other schemes and malformed URIs.
pub fn paths(uris: &[String]) -> Vec<PathBuf> {
    uris.iter().filter_map(|u| olo_xdg::open::file_uri_path(u)).collect()
}

impl FileManager {
    fn show(&self, uris: &[String]) {
        let local = paths(uris);
        if !local.is_empty() {
            (self.reveal)(local);
        }
    }
}

#[zbus::interface(name = "org.freedesktop.FileManager1")]
impl FileManager {
    fn show_folders(&self, uris: Vec<String>, _startup_id: String) {
        self.show(&uris);
    }

    fn show_items(&self, uris: Vec<String>, _startup_id: String) {
        self.show(&uris);
    }

    /// (Tracker's Get Info is its folder window, the item selected.)
    fn show_item_properties(&self, uris: Vec<String>, _startup_id: String) {
        self.show(&uris);
    }
}

/// Serve it on the session bus until the connection drops: at once if
/// the name is free or its owner lets it be taken, else as soon as its
/// owner lets it go; and `true` if it's ours now.
///
/// Waiting in line, not giving up: an owner that doesn't allow the name
/// taken from it (Nautilus, started by D-Bus activation as the system's
/// FileManager1 service while no Tracker had the name, or the last
/// Tracker's connection not yet gone as Tracker restarts after an
/// upgrade) once kept Tracker out for the rest of the session, and every
/// program's "show in folder" went nowhere (Ben's Chrome, 2026-11-04: the
/// journal said "name already taken" at each upgrade). Allowing it taken
/// from us: the next Tracker takes it over at once.
pub fn serve(reveal: impl Fn(Vec<PathBuf>) + Send + Sync + 'static) -> zbus::Result<(zbus::blocking::Connection, bool)> {
    let conn = zbus::blocking::connection::Builder::session()?.serve_at(PATH, FileManager { reveal: Box::new(reveal) })?.build()?;
    let flags = zbus::fdo::RequestNameFlags::ReplaceExisting | zbus::fdo::RequestNameFlags::AllowReplacement;
    let ours = match conn.request_name_with_flags(NAME, flags)? {
        zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner => true,
        // (In line: the bus gives it to us when its owner goes.)
        _ => false,
    };
    Ok((conn, ours))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_manager_ignores_empty_requests_and_keeps_distinct_unix_names() {
        use std::os::unix::ffi::OsStrExt as _;
        let (sent, received) = std::sync::mpsc::channel();
        let manager = FileManager { reveal: Box::new(move |paths| sent.send(paths).unwrap()) };
        manager.show_items(vec!["file://remote.invalid/file".into()], String::new());
        manager.show_folders(Vec::new(), String::new());
        manager.show_item_properties(vec!["file:///a%00b".into()], String::new());
        manager.show_items(vec!["file:///notes%FF".into(), "file:///notes%EF%BF%BD".into()], String::new());
        let raw = PathBuf::from(std::ffi::OsStr::from_bytes(b"/notes\xff"));
        assert_eq!(received.try_iter().collect::<Vec<_>>(), [vec![raw, PathBuf::from("/notes�")]]);
    }

    #[test]
    fn reveal_skips_malformed_file_uris() {
        let uris = ["file:///a%20b.pdf", "https://example.invalid/x", "file:///a%2", "file:///a%00b", "file:///a?b", "file:///a#b", "file://localhost/a%3fb%23c"].map(str::to_owned);
        assert_eq!(paths(&uris), [PathBuf::from("/a b.pdf"), PathBuf::from("/a?b#c")]);
    }

    #[test]
    fn reveal_accepts_one_local_uri_per_argument() {
        let uris = [
            "FILE:///a",
            "file:/b ",
            "file://other.invalid/c",
            "rex://local/d",
            "rex://host/e",
            "armada://host/~/f",
            "file:///g\nfile:///h",
            "file:///i\rj",
            "file:///k\r\n",
            "file:///line%0Abreak",
            "/plain",
        ]
        .map(str::to_owned);
        assert_eq!(paths(&uris), ["/a", "/b ", "/line\nbreak"].map(PathBuf::from));
    }
}

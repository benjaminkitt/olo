//! The clipboard.
//!
//! What's copied is offered to other programs by the display thread;
//! what another program copied is read on a worker, when it's asked for
//! (that program writes it when it gets round to it, or never, if it's
//! stuck), and handed back in a message. Nothing here blocks: whether
//! there's text to paste ([`has_text`]) is as the display thread last
//! heard, kept where any thread reads it.

use std::sync::atomic::{AtomicU64, Ordering};

use olo_sync::RwLock;

use crate::{
    ClipboardEntry, ClipboardItem, ClipboardReceipt, ClipboardString, ImageFormat, LinuxClient,
    display::{OnDisplay, display},
};

/// The plain-text formats accepted by Paste.
pub const TEXT_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// What's on the clipboard, as the display thread last heard.
#[derive(Default)]
struct Offer {
    types: Vec<String>,
    /// This program's own copy, if it's what's there.
    own: Option<ClipboardItem>,
}

static OFFER: RwLock<Offer> = RwLock::new(Offer { types: Vec::new(), own: None });

/// What's on the clipboard is looked at again (on the display thread:
/// it changed, or this program put something there).
pub(crate) fn refresh(on: &OnDisplay) {
    let (types, own) = match on.client.wayland() {
        Some(client) => (client.clipboard_types(), client.own_clipboard()),
        // (No display: this program's own copy is all there is.)
        None => {
            let own = OFFER.read().unwrap_or_else(|e| e.into_inner()).own.clone();
            (own.as_ref().map(|item| item.mime_types(&TEXT_TYPES)).unwrap_or_default(), own)
        }
    };
    *OFFER.write().unwrap_or_else(|e| e.into_inner()) = Offer { types, own };
}

/// How often this program has put something on the clipboard.
static COPIES: AtomicU64 = AtomicU64::new(0);

/// A count of what this program has put on the clipboard, by any means: another than before
/// says something was copied since. (Not what other programs copy, which a window without
/// the keyboard isn't told of.) For a copy that takes a while to have its text, so that it
/// never takes the place of a later one.
pub fn copies() -> u64 {
    COPIES.load(Ordering::Acquire)
}

/// Puts `item` on the clipboard.
pub fn write(item: ClipboardItem) {
    COPIES.fetch_add(1, Ordering::AcqRel);
    display().post(move |on| put(on, item));
}

fn put(on: &OnDisplay, item: ClipboardItem) {
    match on.client.wayland() {
        Some(client) => client.write_to_clipboard(item),
        None => OFFER.write().unwrap_or_else(|e| e.into_inner()).own = Some(item),
    }
    refresh(on);
}

/// Puts what `with` makes of this program's own copy in its place, if
/// that is what's on the clipboard: decided on the display thread, so
/// nothing copied since, here or in another program, is lost to it.
pub fn replace_own(with: impl FnOnce(&ClipboardItem) -> Option<ClipboardItem> + Send + 'static) {
    display().post(move |on| {
        let own = match on.client.wayland() {
            Some(client) => client.own_clipboard(),
            None => OFFER.read().unwrap_or_else(|e| e.into_inner()).own.clone(),
        };
        if let Some(item) = own.and_then(|own| with(&own)) {
            COPIES.fetch_add(1, Ordering::AcqRel);
            put(on, item);
        }
    });
}

/// Takes `item` off the clipboard if it's still there and this
/// program's (nothing else copied since).
pub fn withdraw(item: ClipboardItem) {
    display().post(move |on| {
        if let Some(client) = on.client.wayland() {
            client.withdraw_clipboard(&item);
        }
        refresh(on);
    });
}

/// The MIME types what's on the clipboard is offered as (to enable a
/// Paste of files, a picture or text).
pub fn types() -> Vec<String> {
    OFFER.read().unwrap_or_else(|e| e.into_inner()).types.clone()
}

/// Whether there's text to paste (without reading it).
pub fn has_text() -> bool {
    let offer = OFFER.read().unwrap_or_else(|e| e.into_inner());
    match &offer.own {
        // (By reference: a large copy isn't copied again each time this is asked.)
        Some(own) => own.entries().iter().any(|entry| matches!(entry, ClipboardEntry::String(_))),
        None => offer.types.iter().any(|t| TEXT_TYPES.contains(&t.as_str())),
    }
}

/// What's on the clipboard (its text, else a picture; this program's own
/// copy whole, as it was copied), handed to `then` when it has come:
/// another program's is read on a worker, so one slow to give it, or
/// that never does, holds nothing up. `then` runs on some other thread:
/// have it send a message.
pub fn paste_item(then: impl FnOnce(Option<ClipboardItem>) + Send + 'static) {
    read_item(false, then);
}

/// What's on the clipboard for a document that takes pictures. Another
/// program's copy is taken in this order:
///
/// 1. A copied file that is one picture (a `text/uri-list` naming one
///    picture file here, as Tracker's Copy puts it there, and Screenshot's
///    shortcut, Save and its notification's Copy): the picture, as it's
///    offered beside the list, else read from the file.
/// 2. Otherwise its text, when text is offered (a spreadsheet's cells,
///    offered with a picture of them, paste as text).
/// 3. Otherwise a picture offered (a picture copied as one).
///
/// The text comes with the picture, for a document that can't read the
/// picture after all. A picture is one of [`PICTURE_TYPES`] (a file: by
/// its name, [`PICTURE_NAMES`]), never empty, and none past
/// [`OFFERED_MOST`] (a file: [`PICTURE_MOST`]). This program's own copy
/// comes whole, as [`paste_item`] gives it.
pub fn paste_with_picture(then: impl FnOnce(Option<ClipboardItem>) + Send + 'static) {
    read_item(true, then);
}

/// The pictures a document that takes pictures is given: those StyledEdit
/// reads, by their MIME types. SVG, a drawing, isn't one.
pub const PICTURE_TYPES: [&str; 10] = ["image/png", "image/jpeg", "image/webp", "image/gif", "image/bmp", "image/tiff", "image/heic", "image/heif", "image/avif", "image/jxl"];

/// The picture files a document that takes pictures is given, by their
/// names' endings (in any case), and their types: those StyledEdit's
/// Insert Picture opens.
const PICTURE_NAMES: [(&str, &str); 12] = [
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("webp", "image/webp"),
    ("gif", "image/gif"),
    ("bmp", "image/bmp"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("heic", "image/heic"),
    ("heif", "image/heif"),
    ("avif", "image/avif"),
    ("jxl", "image/jxl"),
];

/// The most of a copied picture file [`paste_with_picture`] reads.
const PICTURE_MOST: u64 = 64 << 20;

/// The most of a picture offered as one that's read (Screenshot copies
/// one of up to 128 MiB).
pub const OFFERED_MOST: usize = 128 << 20;

/// The most of a copied file list that's read for a picture.
const FILE_LIST_MOST: usize = 64 << 10;

/// [`paste_item`], and with `picture` [`paste_with_picture`].
fn read_item(picture: bool, then: impl FnOnce(Option<ClipboardItem>) + Send + 'static) {
    display().post(move |on| {
        let Some(client) = on.client.wayland() else {
            then(OFFER.read().unwrap_or_else(|e| e.into_inner()).own.clone());
            return;
        };
        if let Some(own) = client.own_clipboard() {
            then(Some(own));
            return;
        }
        let types = client.clipboard_types();
        let offered = |mime: &str| types.iter().any(|t| t == mime);
        let text = TEXT_TYPES.into_iter().find(|t| offered(t));
        let files = (picture && offered(FILE_LIST)).then_some(FILE_LIST);
        let image = if picture { PICTURE_TYPES.into_iter().find(|t| offered(t)) } else { <ImageFormat as strum::IntoEnumIterator>::iter().map(ImageFormat::mime_type).find(|t| offered(t)) };
        // (The picture only where it could be the one pasted: with a file
        // list, or with no text. All asked for now, from this one offer,
        // in the order they're read, so a program that writes each in
        // turn is never left waiting on one that isn't read yet.)
        let image = image.filter(|_| files.is_some() || text.is_none());
        let files = files.and_then(|t| client.receive_clipboard(t, FILE_LIST_MOST));
        let text = text.and_then(|t| client.receive_clipboard(t, usize::MAX));
        let most = if picture { OFFERED_MOST } else { usize::MAX };
        let image = image.and_then(|t| Some((t, client.receive_clipboard(t, most)?)));
        if image.is_none() && files.is_none() && text.is_none() {
            then(None);
            return;
        }
        let read = move || {
            let take = |r: ClipboardReceipt| match r {
                ClipboardReceipt::Ready(bytes) => bytes.ok(),
                ClipboardReceipt::Read(read) => read().ok(),
            };
            // (A list that isn't UTF-8 is passed over, since reading it
            // loosely could name a different file.)
            let file = files.and_then(take).and_then(|list| picture_file(std::str::from_utf8(&list).ok()?));
            let text = text.and_then(take).and_then(|b| String::from_utf8(b).ok());
            let mut entries = Vec::new();
            if file.is_some() || text.is_none() {
                // (An empty picture is none, where one is wanted.)
                let offered = image.and_then(|(t, r)| Some(picture_entry(t, take(r).filter(|b| !picture || !b.is_empty())?)));
                entries.extend(offered.or_else(|| file.and_then(|(path, t)| read_picture_file(&path, t))));
            }
            // (Windows' line ends made Unix's.)
            if let Some(t) = text {
                entries.push(ClipboardEntry::String(ClipboardString::new(t.replace("\r\n", "\n"))));
            }
            (!entries.is_empty()).then(|| ClipboardItem::from_entries(entries))
        };
        olo_app::pool::run(move || then(read())).detach();
    });
}

/// The files a file manager copies, one URI a line.
const FILE_LIST: &str = "text/uri-list";

/// `bytes` of a picture offered as `mime`, as an entry.
fn picture_entry(mime: &str, bytes: Vec<u8>) -> ClipboardEntry {
    match ImageFormat::from_mime_type(mime) {
        Some(format) => ClipboardEntry::Image(crate::Image::from_bytes(format, bytes)),
        None => ClipboardEntry::Data(crate::ClipboardData { mime: mime.to_owned(), bytes: bytes.into() }),
    }
}

/// The picture file a list of copied files (`text/uri-list`) names when
/// it names one picture file here and nothing else, and its type, by its
/// name ([`PICTURE_NAMES`]: never the MIME database, which a computer
/// may lack). Nothing is opened.
fn picture_file(list: &str) -> Option<(std::path::PathBuf, &'static str)> {
    let mut uris = list.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    let (Some(uri), None) = (uris.next(), uris.next()) else { return None };
    let path = crate::file_uri_path(uri)?;
    let ending = path.extension()?.to_str()?.to_ascii_lowercase();
    let (_, mime) = PICTURE_NAMES.into_iter().find(|(e, _)| *e == ending)?;
    Some((path, mime))
}

/// The picture file at `path`, of type `mime`, read whole: none if it
/// isn't a plain file, is empty or is past [`PICTURE_MOST`].
fn read_picture_file(path: &std::path::Path, mime: &str) -> Option<ClipboardEntry> {
    use std::{io::Read as _, os::unix::fs::OpenOptionsExt as _};
    // (A plain file only, as opened: a pipe named "x.png" would hold the
    // open and the read up for good, so it's opened without waiting and
    // what was opened is looked at, never the name again.)
    let file = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path).ok()?;
    let found = file.metadata().ok()?;
    if !found.is_file() || found.len() > PICTURE_MOST {
        return None;
    }
    let mut bytes = Vec::new();
    // (Not one past the most however the file grows as it's read.)
    file.take(PICTURE_MOST + 1).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > PICTURE_MOST {
        return None;
    }
    Some(picture_entry(mime, bytes))
}

/// What's on the clipboard as the first of `wanted` it's offered as (one
/// ending in `/`, as `image/`, stands for any of that kind): its type
/// and data, handed to `then` when it has come (as [`paste_item`]). None
/// if it has none of them.
pub fn paste_as(wanted: Vec<String>, then: impl FnOnce(Option<(String, Vec<u8>)>) + Send + 'static) {
    display().post(move |on| {
        let Some(client) = on.client.wayland() else {
            then(None);
            return;
        };
        let types = client.clipboard_types();
        let found = wanted.iter().find_map(|w| types.iter().find(|t| if w.ends_with('/') { t.starts_with(w.as_str()) } else { *t == w }));
        let Some(mime) = found.cloned() else {
            then(None);
            return;
        };
        match client.receive_clipboard(&mime, usize::MAX) {
            None => then(None),
            Some(ClipboardReceipt::Ready(bytes)) => then(bytes.ok().map(|bytes| (mime, bytes))),
            Some(ClipboardReceipt::Read(read)) => olo_app::pool::run(move || then(read().ok().map(|bytes| (mime, bytes)))).detach(),
        }
    });
}

/// Why a representation from a clipboard offer could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    TooLarge,
    Unavailable,
}

pub type Transfer = Result<Vec<u8>, ReadError>;

/// Choose exact formats and byte ceilings from one clipboard offer. All
/// chosen transfers are opened on the display thread in that turn, so a
/// fallback representation still comes from the original selection.
/// A size refusal is distinct from a lost offer or a failed transfer.
pub fn paste_bounded(choose: impl FnOnce(&[String]) -> Vec<(&'static str, usize)> + Send + 'static, then: impl FnOnce(Vec<(&'static str, Transfer)>) + Send + 'static) {
    paste_receipts(choose, move |receipts| then(read_transfers(receipts).collect()));
}

/// Choose bounded representations from one offer, in the order to try them.
/// The display thread opens them together. A worker reads and passes them to
/// `accept` until it returns a value, then closes the remaining transfers.
pub fn paste_bounded_first<M, T>(
    choose: impl FnOnce(&[String]) -> Vec<(M, usize)> + Send + 'static,
    accept: impl FnMut(M, Transfer) -> Option<T> + Send + 'static,
    then: impl FnOnce(Option<T>) + Send + 'static,
) where
    M: AsRef<str> + Send + 'static,
{
    paste_receipts(choose, move |receipts| then(first_transfer(receipts, accept)));
}

type Receipts<M> = Vec<(M, Option<ClipboardReceipt>)>;

fn paste_receipts<M: AsRef<str> + Send + 'static>(choose: impl FnOnce(&[String]) -> Vec<(M, usize)> + Send + 'static, then: impl FnOnce(Receipts<M>) + Send + 'static) {
    display().post(move |on| {
        let receipts = match on.client.wayland() {
            Some(client) => choose(&client.clipboard_types())
                .into_iter()
                .map(|(mime, limit)| {
                    let receipt = client.receive_clipboard(mime.as_ref(), limit);
                    (mime, receipt)
                })
                .collect(),
            None => {
                let offer = OFFER.read().unwrap_or_else(|e| e.into_inner());
                choose(&offer.types)
                    .into_iter()
                    .map(|(mime, limit)| {
                        let receipt = offer.own.as_ref().map(|item| ClipboardReceipt::Ready(item.bytes_for_at_most(mime.as_ref(), limit)));
                        (mime, receipt)
                    })
                    .collect()
            }
        };
        olo_app::pool::run(move || then(receipts)).detach();
    });
}

fn first_transfer<M, T>(receipts: Receipts<M>, mut accept: impl FnMut(M, Transfer) -> Option<T>) -> Option<T> {
    read_transfers(receipts).find_map(|(mime, data)| accept(mime, data))
}

fn read_transfers<M>(receipts: Receipts<M>) -> impl Iterator<Item = (M, Transfer)> {
    receipts.into_iter().map(|(mime, receipt)| {
        let data = match receipt {
            Some(ClipboardReceipt::Ready(data)) => data,
            Some(ClipboardReceipt::Read(read)) => read(),
            None => Err(ReadError::Unavailable),
        };
        (mime, data)
    })
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

    #[test]
    fn a_usable_transfer_does_not_read_the_later_picture() {
        let receipts = vec![
            ("text/uri-list", Some(ClipboardReceipt::Ready(Err(ReadError::TooLarge)))),
            ("text/plain", Some(ClipboardReceipt::Read(Box::new(|| Ok(b"caption".to_vec()))))),
            ("image/png", Some(ClipboardReceipt::Read(Box::new(|| panic!("pasting the caption also read the picture"))))),
        ];
        let result = first_transfer(receipts, |mime, data| data.ok().map(|bytes| (mime, bytes)));
        assert_eq!(result, Some(("text/plain", b"caption".to_vec())));
    }

    /// What a copied file list pastes as in a document that takes
    /// pictures, read as [`paste_with_picture`] reads it when no picture
    /// is offered beside the list: the type and bytes of the picture.
    fn pasted(list: &str) -> Option<(String, Vec<u8>)> {
        let (path, mime) = picture_file(list)?;
        match read_picture_file(&path, mime)? {
            ClipboardEntry::Image(i) => Some((i.format.mime_type().to_owned(), i.bytes)),
            ClipboardEntry::Data(d) => Some((d.mime, d.bytes.to_vec())),
            ClipboardEntry::String(_) => None,
        }
    }

    /// `path` as a file manager copies it: a URI, what a URI can't hold
    /// %-escaped (a folder of tests with a `%`, `#` or `?` in it too).
    fn uri_of(path: &std::path::Path) -> String {
        let mut uri = String::from("file://");
        for &b in path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                uri.push(b as char);
            } else {
                uri.push_str(&format!("%{b:02X}"));
            }
        }
        uri
    }

    /// A copied file list that names one picture file on this computer
    /// pastes as that picture, whatever comments and blank lines it holds,
    /// however its name is escaped, and in whatever case its name ends; in
    /// a format the kit has no type for (HEIC, HEIF), by its MIME type.
    /// Two files, a file that isn't a picture, a drawing (SVG), an empty
    /// picture, a pipe named as a picture (refused at once, never waited
    /// on), a picture past the most read, a file on another computer and a
    /// URI that isn't a plain path are not. All of it holds on a computer
    /// with no MIME database: it's run again in a child with none.
    #[test]
    fn a_copied_picture_file_is_read_as_the_picture_and_nothing_else_is() {
        const CHILD: &str = "OLO_TEST_NO_MIME_DATABASE";
        if std::env::var_os(CHILD).is_none() {
            let home = test_dir::new("clipboard-no-mime-");
            let none = home.path().join("none");
            std::fs::create_dir(&none).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "clipboard::tests::a_copied_picture_file_is_read_as_the_picture_and_nothing_else_is", "--test-threads=1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .env("XDG_DATA_HOME", &none)
                .env("XDG_DATA_DIRS", &none)
                .env("XDG_CONFIG_HOME", &none)
                .env(CHILD, "1")
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            // (The child's output ends when it exits; one that hangs is ended by its PID.)
            let mut output = child.stdout.take().unwrap();
            let (done, ended) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut log = String::new();
                let _ = std::io::Read::read_to_string(&mut output, &mut log);
                let _ = done.send(log);
            });
            let Ok(log) = ended.recv_timeout(std::time::Duration::from_secs(75)) else {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the hang guard expired: the child with no MIME database ran past 75 s");
            };
            assert!(child.wait().unwrap().success() && log.contains("1 passed"), "with no MIME database: {log}");
        }
        let dir = test_dir::new("clipboard-");
        let at = |name: &str| dir.path().join(name);
        let uri = |name: &str| uri_of(&at(name));
        let png = b"\x89PNG\r\n\x1a\nthe rest isn't read here";
        std::fs::write(at("green.png"), png).unwrap();
        let heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
        std::fs::write(at("photo.heic"), heic).unwrap();
        std::fs::write(at("notes.txt"), "words").unwrap();
        std::fs::write(at("drawing.svg"), "<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
        std::fs::write(at("empty.png"), "").unwrap();
        let green = Some(("image/png".to_owned(), png.to_vec()));

        assert_eq!(pasted(&uri("green.png")), green);
        assert_eq!(pasted(&format!("# copied\r\n\r\n{}\r\n", uri("green.png"))), green, "the picture under a comment");
        assert_eq!(pasted(&uri("photo.heic")), Some(("image/heic".to_owned(), heic.to_vec())), "a HEIC photo");
        std::fs::write(at("photo.heif"), heic).unwrap();
        assert_eq!(pasted(&uri("photo.heif")), Some(("image/heif".to_owned(), heic.to_vec())), "a HEIF photo");
        std::fs::write(at("SHOUTED.PNG"), png).unwrap();
        assert_eq!(pasted(&uri("SHOUTED.PNG")), green, "a name ending in capitals");
        assert_eq!(pasted(&format!("{}\n{}\n", uri("green.png"), uri("green.png"))), None, "two files");
        assert_eq!(pasted(&uri("notes.txt")), None, "a file that isn't a picture");
        assert_eq!(pasted(&uri("drawing.svg")), None, "a drawing");
        assert_eq!(pasted(&uri("empty.png")), None, "an empty picture");

        let fifo = std::ffi::CString::new(at("pipe.png").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (sent, got) = std::sync::mpsc::channel();
        let pipe = uri("pipe.png");
        std::thread::spawn(move || {
            let _ = sent.send(pasted(&pipe).is_none());
        });
        // (A hang guard: an open that waits for a writer never ends.)
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(75)), Ok(true), "a pipe named as a picture");

        std::fs::File::create(at("big.png")).unwrap().set_len(PICTURE_MOST + 1).unwrap();
        assert_eq!(pasted(&uri("big.png")), None, "a picture past the most read");

        // Only a file on this computer: a URI naming another computer
        // isn't read from this one's path of the same name.
        let here = uri("green.png");
        let named = |host: &str| here.replacen("file://", &format!("file://{host}"), 1);
        assert_eq!(pasted(&named("other-host")), None, "a file on another computer");
        assert_eq!(pasted(&named("LocalHost")), green, "localhost's picture");
        // Escapes undone as bytes: a space, and a name that isn't UTF-8.
        std::fs::write(at("green one.png"), png).unwrap();
        assert_eq!(pasted(&uri("green one.png")), green, "an escaped space");
        std::fs::write(dir.path().join(std::ffi::OsString::from_vec(b"gr\xe9en.png".to_vec())), png).unwrap();
        assert_eq!(pasted(&here.replace("green.png", "gr%E9en.png")), green, "a name that isn't UTF-8");
        // What isn't a plain path names nothing, though green.png is there.
        for (end, what) in [("green.png?x", "a query"), ("green.png#x", "a fragment"), ("green%2.png", "a broken escape"), ("green.png%00", "a NUL")] {
            assert_eq!(pasted(&here.replace("green.png", end)), None, "{what}");
        }
    }

    // This program's own copy has text to paste when it holds a text entry,
    // an empty one too, and none when it holds only data of another kind.
    #[test]
    fn has_text_answers_for_this_programs_own_copy() {
        let own = |item| *OFFER.write().unwrap_or_else(|e| e.into_inner()) = Offer { types: Vec::new(), own: item };
        own(Some(ClipboardItem::new_string("fictional text".into())));
        assert!(has_text(), "a copy of text");
        own(Some(ClipboardItem::new_string(String::new())));
        assert!(has_text(), "a copy of empty text");
        own(Some(ClipboardItem::new_data("text/uri-list", b"file:///fictional".as_slice())));
        assert!(!has_text(), "a copy of a file");
        own(Some(ClipboardItem::new_data("text/uri-list", b"file:///fictional".as_slice()).and_data("x-special/fictional", b"x".as_slice())));
        assert!(!has_text(), "a copy of data in two forms");
        own(None);
        assert!(!has_text(), "nothing of this program's, and nothing offered");
    }
}

//! The clipboard.
//!
//! What's copied is offered to other programs by the display thread;
//! what another program copied is read on a worker, when it's asked for
//! (that program writes it when it gets round to it, or never, if it's
//! stuck), and handed back in a message. Nothing here blocks: whether
//! there's text to paste ([`has_text`]) is as the display thread last
//! heard, kept where any thread reads it.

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

/// Puts `item` on the clipboard.
pub fn write(item: ClipboardItem) {
    display().post(move |on| {
        match on.client.wayland() {
            Some(client) => client.write_to_clipboard(item),
            None => OFFER.write().unwrap_or_else(|e| e.into_inner()).own = Some(item),
        }
        refresh(on);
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
        Some(own) => own.text().is_some(),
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

/// What's on the clipboard for a document that takes pictures: the
/// picture first (copied as one, or a picture file copied, as Tracker's
/// Copy and Screenshot's put it), then its text, so the document takes
/// the picture where [`paste_item`] would give only the file's path.
/// As [`paste_item`] otherwise.
pub fn paste_with_picture(then: impl FnOnce(Option<ClipboardItem>) + Send + 'static) {
    read_item(true, then);
}

/// The most of a copied picture file [`paste_with_picture`] reads.
const PICTURE_MOST: u64 = 64 << 20;

/// [`paste_item`], and with `picture` the picture too.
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
        let image = <ImageFormat as strum::IntoEnumIterator>::iter().find(|f| offered(f.mime_type()));
        let receive = |mime: &str| client.receive_clipboard(mime, usize::MAX);
        // (Text alone where there is text and no picture is wanted.)
        let image = image.filter(|_| picture || text.is_none()).and_then(|f| Some((f, receive(f.mime_type())?)));
        let files = if picture && image.is_none() { offered(FILE_LIST).then(|| receive(FILE_LIST)).flatten() } else { None };
        let text = text.and_then(receive);
        if image.is_none() && files.is_none() && text.is_none() {
            then(None);
            return;
        }
        let read = move || {
            let take = |r: ClipboardReceipt| match r {
                ClipboardReceipt::Ready(bytes) => bytes.ok(),
                ClipboardReceipt::Read(read) => read().ok(),
            };
            let mut entries = Vec::new();
            if let Some((format, r)) = image
                && let Some(bytes) = take(r)
            {
                entries.push(ClipboardEntry::Image(crate::Image::from_bytes(format, bytes)));
            }
            if let Some(found) = files.and_then(take).and_then(|list| copied_picture(&String::from_utf8_lossy(&list))) {
                entries.push(ClipboardEntry::Image(found));
            }
            // (Windows' line ends made Unix's.)
            if let Some(t) = text.and_then(take).and_then(|b| String::from_utf8(b).ok()) {
                entries.push(ClipboardEntry::String(ClipboardString::new(t.replace("\r\n", "\n"))));
            }
            (!entries.is_empty()).then(|| ClipboardItem::from_entries(entries))
        };
        olo_app::pool::run(move || then(read())).detach();
    });
}

/// The files a file manager copies, one URI a line.
const FILE_LIST: &str = "text/uri-list";

/// The picture in a list of copied files (`text/uri-list`) that names
/// one picture file here and nothing else, read whole (not one past
/// [`PICTURE_MOST`]).
fn copied_picture(list: &str) -> Option<crate::Image> {
    use std::io::Read as _;
    let mut uris = list.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    let (Some(uri), None) = (uris.next(), uris.next()) else { return None };
    let path = crate::file_uri_path(uri)?;
    let format = ImageFormat::from_mime_type(&olo_xdg::mime::from_name(&path.file_name()?.to_string_lossy())?)?;
    // (A plain file only, looked at before it's opened: a pipe named
    // "x.png" would hold the read up for good.)
    if !std::fs::metadata(&path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    let mut bytes = Vec::new();
    file.take(PICTURE_MOST + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= PICTURE_MOST).then(|| crate::Image::from_bytes(format, bytes))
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
    display().post(move |on| {
        let Some(client) = on.client.wayland() else {
            let offer = OFFER.read().unwrap_or_else(|e| e.into_inner());
            let data = choose(&offer.types)
                .into_iter()
                .map(|(mime, limit)| {
                    let item = offer.own.as_ref().ok_or(ReadError::Unavailable);
                    (mime, item.and_then(|item| item.bytes_for_at_most(mime, limit)))
                })
                .collect();
            drop(offer);
            olo_app::pool::run(move || then(data)).detach();
            return;
        };
        let receipts: Vec<_> = choose(&client.clipboard_types()).into_iter().map(|(mime, limit)| (mime, client.receive_clipboard(mime, limit))).collect();
        olo_app::pool::run(move || {
            let data = receipts
                .into_iter()
                .map(|(mime, receipt)| {
                    let bytes = match receipt {
                        Some(ClipboardReceipt::Ready(bytes)) => bytes,
                        Some(ClipboardReceipt::Read(read)) => read(),
                        None => Err(ReadError::Unavailable),
                    };
                    (mime, bytes)
                })
                .collect();
            then(data);
        })
        .detach();
    });
}

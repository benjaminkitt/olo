//! The clipboard.
//!
//! What's copied is offered to other programs by the display thread;
//! what another program copied is read on a worker, when it's asked for
//! (that program writes it when it gets round to it, or never, if it's
//! stuck), and handed back in a message. Nothing here blocks: whether
//! there's text to paste ([`has_text`]) is as the display thread last
//! heard, kept where any thread reads it.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use olo_sync::{Mutex, RwLock};

use crate::{
    ClipboardEntry, ClipboardItem, ClipboardReceipt, ClipboardString, ImageFormat, LinuxClient, OnClipboard,
    display::{OnDisplay, display},
};

/// The plain-text formats accepted by Paste.
pub const TEXT_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// What's on the clipboard, as the display thread last heard.
#[derive(Default)]
struct Offer {
    types: Vec<String>,
    /// This program's own copy, if it's what's there.
    own: Option<Written>,
}

static OFFER: RwLock<Offer> = RwLock::new(Offer { types: Vec::new(), own: None });

/// What's on the clipboard is looked at again (on the display thread:
/// it changed, or this program put something there).
pub(crate) fn refresh(on: &OnDisplay) {
    let (types, own) = match on.client.wayland() {
        Some(client) => (client.clipboard().types(), client.clipboard().own()),
        // (No display: this program's own copy is all there is.)
        None => {
            let own = OFFER.read().unwrap_or_else(|e| e.into_inner()).own.clone();
            (own.as_ref().map(|copy| copy.item.mime_types(&TEXT_TYPES)).unwrap_or_default(), own)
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

/// Identifies one clipboard write without keeping its contents alive.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WriteId(u64);

impl WriteId {
    /// Withdraws this write only if it is still on the clipboard.
    pub fn withdraw(self) {
        withdraw_if(Withdrawal::Write(self));
    }
}

#[derive(Clone)]
pub(crate) struct Written {
    pub(crate) id: WriteId,
    pub(crate) item: ClipboardItem,
}

impl Written {
    pub(crate) fn new(item: ClipboardItem) -> Self {
        Self { id: WriteId(COPIES.fetch_add(1, Ordering::AcqRel)), item }
    }
}

pub(crate) enum Withdrawal {
    Write(WriteId),
    Item(ClipboardItem),
}

impl Withdrawal {
    pub(crate) fn matches(&self, copy: &Written) -> bool {
        match self {
            Self::Write(id) => *id == copy.id,
            Self::Item(item) => *item == copy.item,
        }
    }
}

/// Puts `item` on the clipboard.
pub fn write(item: ClipboardItem) {
    write_then(item, |_| {});
}

/// Like [`write`], returning an ID for a delayed withdrawal.
pub fn write_tracked(item: ClipboardItem) -> WriteId {
    write_then(item, |_| {})
}

/// [`write`], then tells `then` whether the display took it. It takes a copy
/// only from the program with the keyboard, or whose menu had it and is
/// closing; otherwise what was on the clipboard stays. Copies are answered in
/// the order they were made. `then` is never called inline: it runs on the
/// display thread, or on some other where that has ended (it wasn't taken),
/// which may be before this returns. Have it send a message, and wait for
/// nothing.
pub fn write_then(item: ClipboardItem, then: impl FnOnce(bool) + Send + 'static) -> WriteId {
    let owed = Owed::new(then);
    let copy = Written::new(item);
    let id = copy.id;
    display().post(move |on| put(on, copy, Box::new(move |taken| owed.give(taken))));
    id
}

/// The answers owed to whoever copied or pasted, by the order they asked in:
/// with what to run, where the display can't give one any more.
struct Owing {
    asked: BTreeMap<u64, Option<Box<dyn FnOnce() + Send>>>,
    count: u64,
    /// A worker is giving those.
    giving: bool,
}

static OWING: Mutex<Owing> = Mutex::new(Owing { asked: BTreeMap::new(), count: 0, giving: false });

fn owing() -> olo_sync::MutexGuard<'static, Owing> {
    OWING.lock().unwrap_or_else(|e| e.into_inner())
}

/// An answer owed. Dropped without one, as the display's thread ends or once
/// it has, it is given as nothing: by a worker, after each asked for before.
struct Owed<T: Default + Send + 'static> {
    number: u64,
    then: Option<Box<dyn FnOnce(T) + Send>>,
}

impl<T: Default + Send + 'static> Owed<T> {
    fn new(then: impl FnOnce(T) + Send + 'static) -> Self {
        let mut owing = owing();
        owing.count += 1;
        let number = owing.count;
        owing.asked.insert(number, None);
        Owed { number, then: Some(Box::new(then)) }
    }

    fn give(mut self, answer: T) {
        if let Some(then) = self.then.take() {
            then(answer);
        }
    }
}

impl<T: Default + Send + 'static> Drop for Owed<T> {
    fn drop(&mut self) {
        let mut owing = owing();
        match self.then.take() {
            Some(then) => owing.asked.insert(self.number, Some(Box::new(move || then(T::default())))),
            None => owing.asked.remove(&self.number),
        };
        let due = owing.asked.first_key_value().is_some_and(|(_, late)| late.is_some());
        if due && !std::mem::replace(&mut owing.giving, true) {
            drop(owing);
            // One wake covers this batch, including nested requests.
            #[cfg(target_os = "linux")]
            olo_app::pool::reply(give_late, crate::LinuxDispatcher::send_late);
            #[cfg(not(target_os = "linux"))]
            olo_app::pool::run(give_late).detach();
        }
    }
}

/// Gives the answers the display can't, up to the first it still may.
fn give_late() {
    loop {
        let mut owing = owing();
        let Some(late) = owing.asked.first_entry().filter(|first| first.get().is_some()).and_then(|first| first.remove()) else {
            owing.giving = false;
            return;
        };
        drop(owing);
        // This answer is out of the queue. A panic in its recipient
        // must leave the thread available to deliver the next one.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(late));
    }
}

/// Has the display thread run `f` on what is on the clipboard (None: there is
/// no display) once each copy this program asked for before is taken or
/// refused, and before it hears of anything later: a copy made since is not
/// what is read.
fn read(f: impl FnOnce(Option<OnClipboard<'_>>) + Send + 'static) {
    display().post(move |on| match on.client.wayland() {
        Some(client) if client.copies_asked() => client.after_copies(Box::new(move |there| f(Some(there)))),
        client => f(client.map(|client| client.clipboard())),
    });
}

/// Has the display thread run `f` once no copy of this program's waits for
/// its answer, for what takes the place of the last.
fn settled(f: impl FnOnce(&OnDisplay) + Send + 'static) {
    display().post(move |on| match on.client.wayland() {
        Some(client) if client.copies_asked() => client.after_copies(Box::new(move |_| settled(f))),
        _ => f(on),
    });
}

/// Puts `copy` on the clipboard, and tells `then` whether the display took it.
fn put(on: &OnDisplay, copy: Written, then: Box<dyn FnOnce(bool)>) {
    let taken = match on.client.wayland() {
        // (What is there then is looked at again as the compositor offers it.)
        Some(client) => return client.write_to_clipboard(copy, then),
        None if HEADLESS_REFUSES.load(Ordering::Acquire) => false,
        None => {
            OFFER.write().unwrap_or_else(|e| e.into_inner()).own = Some(copy);
            true
        }
    };
    refresh(on);
    then(taken);
}

static HEADLESS_REFUSES: AtomicBool = AtomicBool::new(false);

/// Headless: no copy is taken while `refuse`, as on a display when the
/// keyboard is in another program's window.
pub fn headless_refuse(refuse: bool) {
    HEADLESS_REFUSES.store(refuse, Ordering::Release);
}

/// Puts what `with` makes of this program's own copy in its place, if
/// that is what's on the clipboard: decided on the display thread, so
/// nothing copied since, here or in another program, is lost to it.
pub fn replace_own(with: impl FnOnce(&ClipboardItem) -> Option<ClipboardItem> + Send + 'static) {
    settled(move |on| {
        let own = match on.client.wayland() {
            Some(client) => client.clipboard().own(),
            None => OFFER.read().unwrap_or_else(|e| e.into_inner()).own.clone(),
        };
        if let Some(item) = own.and_then(|copy| with(&copy.item)) {
            put(on, Written::new(item), Box::new(|_| {}));
        }
    });
}

/// Takes this program's copy off the clipboard if its contents equal `item`.
/// For a timer that must leave a later identical copy alone, use [`write_tracked`].
pub fn withdraw(item: ClipboardItem) {
    withdraw_if(Withdrawal::Item(item));
}

fn withdraw_if(which: Withdrawal) {
    settled(move |on| {
        match on.client.wayland() {
            Some(client) => client.withdraw_clipboard(&which),
            None => {
                let mut offer = OFFER.write().unwrap_or_else(|e| e.into_inner());
                if offer.own.as_ref().is_some_and(|copy| which.matches(copy)) {
                    offer.own = None;
                }
            }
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
        Some(own) => own.item.entries().iter().any(|entry| matches!(entry, ClipboardEntry::String(_))),
        None => offer.types.iter().any(|t| TEXT_TYPES.contains(&t.as_str())),
    }
}

/// What's on the clipboard (its text, else a picture; this program's own
/// copy whole, as it was copied), handed to `then` when it has come:
/// another program's is read on a worker, so one slow to give it, or
/// that never does, holds nothing up. A copy this program asked for before
/// is taken or refused first, so what comes is what is there, whatever it
/// copies next. `then` runs on some other thread, once (with nothing, where
/// the display has gone): have it send a message.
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
/// 2. Otherwise its nonempty text (a spreadsheet's cells,
///    offered with a picture of them, paste as text).
/// 3. Otherwise a picture offered (a picture copied as one).
///
/// The text comes with the picture. If a document can't decode the offered
/// picture, it can try [`CopiedPicture`] before using that text. A picture
/// is one of [`PICTURE_TYPES`] (a file: by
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
    let owed = Owed::new(then);
    read(move |there| {
        let Some(there) = there else {
            return owed.give(OFFER.read().unwrap_or_else(|e| e.into_inner()).own.as_ref().map(|copy| copy.item.clone()));
        };
        if let Some(own) = there.own() {
            return owed.give(Some(own.item));
        }
        let types = there.types();
        let offered = |mime: &str| types.iter().any(|t| t == mime);
        let text = TEXT_TYPES.into_iter().find(|t| offered(t));
        let files = (picture && offered(FILE_LIST)).then_some(FILE_LIST);
        let image = if picture { PICTURE_TYPES.into_iter().find(|t| offered(t)) } else { <ImageFormat as strum::IntoEnumIterator>::iter().map(ImageFormat::mime_type).find(|t| offered(t)) };
        // A text offer may deliver zero bytes. Ask for the picture from
        // this same offer in case we need it. Ask in reading order so a
        // client writing one pipe at a time can finish the first.
        let image = image.filter(|_| picture || text.is_none());
        let files = files.and_then(|t| there.receive(t, FILE_LIST_MOST));
        let text = text.and_then(|t| there.receive(t, usize::MAX));
        let most = if picture { OFFERED_MOST } else { usize::MAX };
        let image = image.and_then(|t| Some((t, there.receive(t, most)?)));
        if image.is_none() && files.is_none() && text.is_none() {
            return owed.give(None);
        }
        let read = move || {
            let take = |r: ClipboardReceipt| match r {
                ClipboardReceipt::Ready(bytes) => bytes.ok(),
                ClipboardReceipt::Read(read) => read().ok(),
            };
            // (A list that isn't UTF-8 is passed over, since reading it
            // loosely could name a different file.)
            let file = files.and_then(take).and_then(|list| picture_file(&list).map(|file| (file, list)));
            let text = text.and_then(take).and_then(|b| String::from_utf8(b).ok()).filter(|text| !picture || !text.is_empty());
            let mut entries = Vec::new();
            if file.is_some() || text.is_none() {
                // (An empty picture is none, where one is wanted.)
                let offered = image.and_then(|(t, r)| Some(picture_entry(t, take(r).filter(|b| !picture || !b.is_empty())?)));
                if let Some(image) = offered {
                    entries.push(image);
                    // Keep the file as a fallback. Its bytes can wait
                    // until a document has tried decoding the offer.
                    if let Some((_, list)) = file {
                        entries.push(ClipboardEntry::Data(crate::ClipboardData { mime: FILE_LIST.into(), bytes: list.into() }));
                    }
                } else if let Some((file, _)) = file {
                    entries.extend(file.read());
                }
            }
            // (Windows' line ends made Unix's.)
            if let Some(t) = text {
                entries.push(ClipboardEntry::String(ClipboardString::new(t.replace("\r\n", "\n"))));
            }
            (!entries.is_empty()).then(|| ClipboardItem::from_entries(entries))
        };
        olo_app::pool::run(move || owed.give(read())).detach();
    });
}

/// The files a file manager copies, one URI a line.
const FILE_LIST: &str = "text/uri-list";

/// The local file offered alongside a picture. A document can try this
/// file if it can't decode the picture it received.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopiedPicture {
    path: std::path::PathBuf,
    mime: &'static str,
}

impl CopiedPicture {
    /// Recognizes a single local picture file without opening it.
    pub fn from_item(item: &ClipboardItem) -> Option<Self> {
        let mut lists = item.entries().iter().filter_map(|entry| match entry {
            ClipboardEntry::Data(data) if data.mime == FILE_LIST => Some(&data.bytes),
            _ => None,
        });
        let list = lists.next()?;
        if lists.next().is_some() {
            return None;
        }
        let picture = item.entries().iter().any(|entry| match entry {
            ClipboardEntry::Image(image) => PICTURE_TYPES.contains(&image.format.mime_type()) && image.bytes.len() <= OFFERED_MOST,
            ClipboardEntry::Data(data) => PICTURE_TYPES.contains(&data.mime.as_str()) && data.bytes.len() <= OFFERED_MOST,
            _ => false,
        });
        if !picture {
            return None;
        }
        picture_file(list)
    }

    /// Reads the file on the caller's worker. Returns nothing for an
    /// empty or unreadable file or one larger than 64 MiB.
    pub fn read(self) -> Option<ClipboardEntry> {
        read_picture_file(&self.path, self.mime)
    }
}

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
fn picture_file(list: &[u8]) -> Option<CopiedPicture> {
    if list.len() > FILE_LIST_MOST {
        return None;
    }
    let mut uris = crate::platform::uri_list_entries(std::str::from_utf8(list).ok()?);
    let (Some(uri), None) = (uris.next(), uris.next()) else { return None };
    let path = crate::file_uri_path(uri)?;
    let ending = path.extension()?.to_str()?.to_ascii_lowercase();
    let (_, mime) = PICTURE_NAMES.into_iter().find(|(e, _)| *e == ending)?;
    Some(CopiedPicture { path, mime })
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
    let owed = Owed::new(then);
    read(move |there| {
        let Some(there) = there else { return owed.give(None) };
        let types = there.types();
        let found = wanted.iter().find_map(|w| types.iter().find(|t| if w.ends_with('/') { t.starts_with(w.as_str()) } else { *t == w }));
        let Some(mime) = found.cloned() else { return owed.give(None) };
        match there.receive(&mime, usize::MAX) {
            None => owed.give(None),
            Some(ClipboardReceipt::Ready(bytes)) => owed.give(bytes.ok().map(|bytes| (mime, bytes))),
            Some(ClipboardReceipt::Read(read)) => olo_app::pool::run(move || owed.give(read().ok().map(|bytes| (mime, bytes)))).detach(),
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
    let owed = Owed::new(then);
    read(move |there| {
        let receipts = match there {
            Some(there) => choose(&there.types())
                .into_iter()
                .map(|(mime, limit)| {
                    let receipt = there.receive(mime.as_ref(), limit);
                    (mime, receipt)
                })
                .collect(),
            None => {
                let offer = OFFER.read().unwrap_or_else(|e| e.into_inner());
                choose(&offer.types)
                    .into_iter()
                    .map(|(mime, limit)| {
                        let receipt = offer.own.as_ref().map(|copy| ClipboardReceipt::Ready(copy.item.bytes_for_at_most(mime.as_ref(), limit)));
                        (mime, receipt)
                    })
                    .collect()
            }
        };
        olo_app::pool::run(move || owed.give(receipts)).detach();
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
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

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

    /// What a document can read from the copied file when it can't
    /// decode the offered picture.
    fn pasted(list: &str) -> Option<(String, Vec<u8>)> {
        let item = ClipboardItem::new_data(FILE_LIST, list.as_bytes()).and_data("image/png", &b"broken"[..]);
        match CopiedPicture::from_item(&item)?.read()? {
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
        let test = "clipboard::tests::a_copied_picture_file_is_read_as_the_picture_and_nothing_else_is";
        let invocation = test_invocation::Invocation { marker: "OLO_TEST_NO_MIME_DATABASE", test, args: &["--exact", test, "--test-threads=1"] };
        if !invocation.is_child() {
            let home = test_dir::new("clipboard-no-mime-");
            let none = home.path().join("none");
            std::fs::create_dir(&none).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            let mut child = invocation
                .prepare(command.env_clear())
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .env("XDG_DATA_HOME", &none)
                .env("XDG_DATA_DIRS", &none)
                .env("XDG_CONFIG_HOME", &none)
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
        assert_eq!(pasted(&uri("missing.png")), None);
        assert_eq!(pasted(&format!("#{}\n{}", "x".repeat(FILE_LIST_MOST), uri("green.png"))), None, "an oversized file list");
        let list = ClipboardItem::new_data(FILE_LIST, uri("green.png").into_bytes());
        assert!(CopiedPicture::from_item(&list).is_none(), "a file list without a picture offer");
        let two = list.and_data("image/png", &b"broken"[..]).and_data(FILE_LIST, uri("photo.heic").into_bytes());
        assert!(CopiedPicture::from_item(&two).is_none(), "two file lists");
        assert_eq!(pasted(&format!("{} \r\n", uri("green.png"))), None, "a trailing space names a different file");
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
        let own = |item: Option<ClipboardItem>| *OFFER.write().unwrap_or_else(|e| e.into_inner()) = Offer { types: Vec::new(), own: item.map(Written::new) };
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

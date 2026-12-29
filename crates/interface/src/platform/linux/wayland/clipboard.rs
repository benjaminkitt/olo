use std::{
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
};

use calloop::{LoopHandle, PostAction};
use filedescriptor::Pipe;
use wayland_client::{
    Connection,
    protocol::{wl_data_offer::WlDataOffer, wl_data_source::WlDataSource},
};

use super::client::OnClipboard;
use crate::{
    ClipboardItem, WaylandClientStatePtr,
    clipboard::{ReadError, Withdrawal, Written},
};

/// Text mime types that we'll offer to other programs.
pub(crate) use crate::clipboard::TEXT_TYPES as TEXT_MIME_TYPES;
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, WaylandClientStatePtr>,

    // Internal clipboard
    selection: Option<Selection>,
    /// Copies the compositor hasn't answered yet, in the order they were
    /// asked for.
    asked: Vec<Asked>,
    copies: u64,
    /// What waits for them, each by the number of the last one it waits for.
    waiting: Vec<(u64, Waiting)>,

    // External clipboard
    cached_read: Option<ClipboardItem>,
    current_offer: Option<DataOffer<WlDataOffer>>,
}

/// A copy of this program's: on the clipboard from when the compositor has
/// taken it until it cancels its source.
struct Selection {
    source: WlDataSource,
    copy: Written,
    /// The type only this copy is offered as, which says the offer that
    /// comes back is of this one.
    mime: String,
}

/// Run once those copies are answered.
type Waiting = Box<dyn FnOnce(OnClipboard<'_>)>;

/// Told whether a copy was taken.
pub(crate) type Then = Box<dyn FnOnce(bool)>;

struct Asked {
    number: u64,
    selection: Selection,
    then: Then,
}

/// What a source's end means.
pub(crate) struct Cancelled {
    /// Whoever asked for a copy that wasn't taken, to be told.
    pub refused: Option<Then>,
    /// The copy that Paste currently offers was taken off.
    pub changed: bool,
    /// Nothing of this program's is on the clipboard, or may be yet.
    pub over: bool,
}

pub(crate) trait ReceiveData {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>);
}

impl ReceiveData for WlDataOffer {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

#[derive(Clone, Debug)]
/// Wrapper for `WlDataOffer` and `ZwpPrimarySelectionOfferV1`, used to help track mime types.
pub(crate) struct DataOffer<T: ReceiveData> {
    pub inner: T,
    mime_types: Vec<String>,
}

impl<T: ReceiveData> DataOffer<T> {
    pub fn new(offer: T) -> Self {
        Self { inner: offer, mime_types: Vec::new() }
    }

    pub fn add_mime_type(&mut self, mime_type: String) {
        self.mime_types.push(mime_type)
    }

    /// Olo: the types it's offered as.
    pub fn mime_types(&self) -> &[String] {
        &self.mime_types
    }

    fn has_mime_type(&self, mime_type: &str) -> bool {
        self.mime_types.iter().any(|t| t == mime_type)
    }
}

impl Clipboard {
    pub fn new(connection: Connection, loop_handle: LoopHandle<'static, WaylandClientStatePtr>) -> Self {
        Self { connection, loop_handle, selection: None, asked: Vec::new(), copies: 0, waiting: Vec::new(), cached_read: None, current_offer: None }
    }

    /// The type of its own the next copy is offered as.
    pub fn next_mime(&mut self) -> String {
        self.copies += 1;
        format!("pid/{}/{}", std::process::id(), self.copies)
    }

    /// The compositor was asked to put `copy` on the clipboard, offered as
    /// `mime` too. What was there before stays this program's until it
    /// answers ([`Self::answered`], [`Self::cancelled`]). The copy's number.
    pub fn ask(&mut self, source: WlDataSource, copy: Written, mime: String, then: Then) -> u64 {
        self.asked.push(Asked { number: self.copies, selection: Selection { source, copy, mime }, then });
        self.copies
    }

    /// The compositor has seen to copy `number`, and hasn't said it is over:
    /// it is on the clipboard. (Not where it doesn't say so (`says`: Olo's
    /// does, olo-copy-answers-v1) and no offer of it came back.) Who to
    /// tell, and what.
    pub fn answered(&mut self, number: u64, says: bool) -> Option<(Then, bool)> {
        let at = self.asked.iter().position(|a| a.number == number)?;
        let Asked { selection, then, .. } = self.asked.remove(at);
        let taken = says || self.current_offer.as_ref().is_some_and(|o| o.has_mime_type(&selection.mime));
        if taken {
            // (The one before was cancelled for it, and has gone.)
            self.selection = Some(selection);
        } else {
            selection.source.destroy();
        }
        Some((then, taken))
    }

    /// The compositor has gone: whoever waits for its answer, to be told no.
    pub fn never_answered(&mut self) -> Vec<Then> {
        self.asked.drain(..).map(|a| a.then).collect()
    }

    /// Whether it isn't known yet which copy of ours is on the clipboard.
    pub fn copies_asked(&self) -> bool {
        !self.asked.is_empty()
    }

    /// Keeps `f` until the copies asked for so far are answered
    /// ([`Self::wait_over`]).
    pub fn after_copies(&mut self, f: Waiting) {
        self.waiting.push((self.copies, f));
    }

    /// What waits no longer.
    pub fn wait_over(&mut self) -> Vec<Waiting> {
        let next = self.asked.first().map_or(u64::MAX, |a| a.number);
        self.waiting.extract_if(.., |(last, _)| *last < next).map(|(_, f)| f).collect()
    }

    /// Whether anything of ours is on the clipboard, or may be yet.
    pub fn has_source(&self) -> bool {
        self.selection.is_some() || !self.asked.is_empty()
    }

    /// Every copy of ours the compositor may still ask for.
    fn selections(&self) -> impl DoubleEndedIterator<Item = &Selection> {
        self.selection.iter().chain(self.asked.iter().map(|a| &a.selection))
    }

    pub fn set_offer(&mut self, data_offer: Option<DataOffer<WlDataOffer>>) {
        self.cached_read = None;
        self.current_offer = data_offer;
    }

    /// Olo: what's on the clipboard if it's ours. (Not a copy that has no
    /// answer yet: read once it has, [`Self::after_copies`].)
    pub fn own(&self) -> Option<Written> {
        self.selection.as_ref().map(|s| s.copy.clone())
    }

    /// Takes a matching selection off, if it is ours and there. Whether it was.
    pub fn withdraw(&mut self, which: &Withdrawal) -> bool {
        let Some(selection) = self.selection.take_if(|s| which.matches(&s.copy)) else { return false };
        selection.source.destroy();
        self.forget_offer(&selection);
        true
    }

    /// A window without the keyboard may never hear about the next
    /// offer. Discard our old one unless another has already arrived.
    fn forget_offer(&mut self, selection: &Selection) {
        if self.current_offer.as_ref().is_some_and(|offer| offer.has_mime_type(&selection.mime)) {
            self.set_offer(None);
        }
    }

    /// Retires the cancelled source: the copy on the clipboard, for
    /// something copied since, or one that wasn't taken.
    pub fn cancelled(&mut self, source: &WlDataSource) -> Cancelled {
        source.destroy();
        let mut refused = None;
        let changed = if let Some(selection) = self.selection.take_if(|s| &s.source == source) {
            self.forget_offer(&selection);
            true
        } else if let Some(at) = self.asked.iter().position(|a| &a.selection.source == source) {
            refused = Some(self.asked.remove(at).then);
            false
        } else {
            false
        };
        let over = (changed || refused.is_some()) && !self.has_source();
        Cancelled { refused, changed, over }
    }

    /// If the write was queued, call `done` once it finishes or its reader leaves.
    pub fn send(&self, source: &WlDataSource, mime_type: String, fd: OwnedFd, done: fn(&mut WaylandClientStatePtr)) -> bool {
        // After a replacement, a pending Send for the old source closes its pipe.
        let selection = self.selections().find(|selection| &selection.source == source);
        let Some(bytes) = selection.and_then(|selection| selection.copy.item.bytes_for(&mime_type)) else { return false };
        self.send_internal(fd, bytes, done)
    }

    /// Olo: the types what's on the clipboard is offered as (ours: what
    /// we put on it).
    pub fn types(&self) -> Vec<String> {
        if let Some(ours) = &self.selection {
            return ours.copy.item.mime_types(&TEXT_MIME_TYPES);
        }
        let Some(offer) = self.current_offer.as_ref() else {
            return Vec::new();
        };
        offer.mime_types().iter().filter(|t| !t.starts_with("pid/")).cloned().collect()
    }

    /// Olo: asks for the clipboard as `mime`: ours at once, else a read
    /// of the pipe the other program writes it to, for a worker (a
    /// program that never finishes writing is given up on after a few
    /// seconds, not waited for on the UI thread).
    pub fn receive(&self, mime: &str, max_bytes: usize) -> Option<crate::ClipboardReceipt> {
        if let Some(ours) = &self.selection {
            return Some(crate::ClipboardReceipt::Ready(ours.copy.item.bytes_for_at_most(mime, max_bytes)));
        }
        let offer = self.current_offer.as_ref()?;
        if !offer.has_mime_type(mime) {
            return None;
        }
        let pipe = Pipe::new().ok()?;
        offer.inner.receive_data(mime.to_string(), unsafe { BorrowedFd::borrow_raw(pipe.write.as_raw_fd()) });
        drop(pipe.write);
        self.connection.flush().ok()?;
        let read = pipe.read;
        Some(crate::ClipboardReceipt::Read(Box::new(move || read_within(read, std::time::Duration::from_secs(5), max_bytes))))
    }

    /// Olo: writes `bytes` to `fd` as the event loop can (a drag's data).
    pub fn send_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        self.send_internal(fd, bytes, |_| {});
    }

    fn send_internal(&self, fd: OwnedFd, bytes: Vec<u8>, done: fn(&mut WaylandClientStatePtr)) -> bool {
        // A client can supply a blocking pipe. Writable means there's
        // room for some data, even when the whole paste won't fit.
        let mut file = filedescriptor::FileDescriptor::new(fd);
        if bytes.is_empty() || file.set_non_blocking(true).is_err() {
            return false;
        }
        let mut written = 0;
        let source = calloop::generic::Generic::new(file, calloop::Interest::WRITE, calloop::Mode::Level);
        self.loop_handle.insert_source(source, move |_, file, this| {
            // SAFETY: the descriptor stays in the registered source.
            let file = unsafe { file.get_mut() };
            match file.write(&bytes[written..]) {
                Ok(n) if n > 0 => {
                    written += n;
                    if written < bytes.len() {
                        return Ok(PostAction::Continue);
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => return Ok(PostAction::Continue),
                _ => {}
            }
            done(this);
            Ok(PostAction::Remove)
        }).is_ok()
    }
}

/// Olo: all of what's written to `fd` until it's closed, unless that takes
/// longer than `limit` or sends more than `max_bytes`.
fn read_within(mut fd: filedescriptor::FileDescriptor, limit: std::time::Duration, max_bytes: usize) -> crate::clipboard::Transfer {
    use std::io::Read as _;
    let deadline = std::time::Instant::now() + limit;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let left = deadline.checked_duration_since(std::time::Instant::now()).ok_or(ReadError::Unavailable)?;
        let mut poll = [filedescriptor::pollfd { fd: fd.as_raw_fd(), events: filedescriptor::POLLIN, revents: 0 }];
        if filedescriptor::poll(&mut poll, Some(left)).map_err(|_| ReadError::Unavailable)? == 0 {
            return Err(ReadError::Unavailable);
        }
        match fd.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) if n <= max_bytes - out.len() => out.extend_from_slice(&buf[..n]),
            Ok(_) => return Err(ReadError::TooLarge),
            Err(e) if e.kind() == ErrorKind::Interrupted || e.kind() == ErrorKind::WouldBlock => {}
            Err(_) => return Err(ReadError::Unavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, io::Read as _, os::unix::net::UnixStream, rc::Rc, time::Duration};
    use wayland_client::{Proxy as _, protocol::wl_data_device_manager::WlDataDeviceManager};

    struct Fixture {
        clipboard: Clipboard,
        event_loop: calloop::EventLoop<'static, WaylandClientStatePtr>,
        sources: [WlDataSource; 3],
        /// What the copies were told, by their text.
        told: Rc<RefCell<Vec<(String, bool)>>>,
        _peer: UnixStream,
    }

    impl Fixture {
        fn new() -> Self {
            let (socket, peer) = UnixStream::pair().unwrap();
            let connection = Connection::from_socket(socket).unwrap();
            let queue = connection.new_event_queue::<WaylandClientStatePtr>();
            let handle = queue.handle();
            let registry = connection.display().get_registry(&handle, ());
            let manager: WlDataDeviceManager = registry.bind(1, 3, &handle, ());
            let sources = std::array::from_fn(|_| manager.create_data_source(&handle, ()));
            let event_loop = calloop::EventLoop::try_new().unwrap();
            let clipboard = Clipboard::new(connection, event_loop.handle());
            Self { clipboard, event_loop, sources, told: Rc::default(), _peer: peer }
        }

        /// Asks for a copy of `text`: its number.
        fn copy(&mut self, source: &WlDataSource, text: &str) -> u64 {
            self.copy_written(source, Written::new(ClipboardItem::new_string(text.into())), text)
        }

        fn copy_written(&mut self, source: &WlDataSource, copy: Written, name: &str) -> u64 {
            let (told, name) = (self.told.clone(), name.to_owned());
            let mime = self.clipboard.next_mime();
            self.clipboard.ask(source.clone(), copy, mime, Box::new(move |taken| told.borrow_mut().push((name, taken))))
        }

        /// Olo's compositor has answered copy `number`, and tells whoever asked.
        fn answer(&mut self, number: u64) {
            if let Some((then, taken)) = self.clipboard.answered(number, true) {
                then(taken);
            }
        }

        /// The compositor cancels `source`, and whoever asked for it is told.
        fn cancel(&mut self, source: &WlDataSource) -> Cancelled {
            let mut ended = self.clipboard.cancelled(source);
            if let Some(then) = ended.refused.take() {
                then(false);
            }
            ended
        }

        fn ask(&self, source: &WlDataSource) -> UnixStream {
            let (reader, writer) = UnixStream::pair().unwrap();
            reader.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            self.clipboard.send(source, "text/plain".into(), writer.into(), |_| {});
            reader
        }

        fn dispatch(&mut self) {
            self.event_loop.dispatch(Duration::from_secs(1), &mut WaylandClientStatePtr::detached()).unwrap();
        }
    }

    fn read(mut reader: UnixStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn a_slow_paste_leaves_the_display_free_to_dispatch() {
        let mut fixture = Fixture::new();
        let source = fixture.sources[0].clone();
        let text = "x".repeat(2 << 20);
        let copy = fixture.copy(&source, &text);
        fixture.answer(copy);
        let (mut reader, writer) = std::io::pipe().unwrap();
        fixture.clipboard.send(&source, "text/plain".into(), writer.into(), |_| {});

        // The client waits for the display to process another event
        // before it drains the pipe. Close it if dispatch gets stuck.
        let (resume, wait) = std::sync::mpsc::channel();
        let client = std::thread::spawn(move || {
            wait.recv_timeout(Duration::from_secs(3)).ok()?;
            let mut data = Vec::new();
            reader.read_to_end(&mut data).unwrap();
            Some(data)
        });
        fixture.dispatch();
        resume.send(()).expect("the display blocked on a full clipboard pipe");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !client.is_finished() {
            assert!(std::time::Instant::now() < deadline, "the clipboard write did not resume");
            fixture.event_loop.dispatch(Duration::from_millis(10), &mut WaylandClientStatePtr::detached()).unwrap();
        }
        assert!(client.join().unwrap().is_some_and(|data| data == text.as_bytes()));
    }

    #[test]
    fn a_late_send_closes_while_the_original_write_and_current_source_keep_their_bytes() {
        let mut fixture = Fixture::new();
        let [first, second, _] = fixture.sources.clone();

        let copy = fixture.copy(&first, "first copy");
        fixture.answer(copy);
        let queued = fixture.ask(&first);
        let copy = fixture.copy(&second, "second copy");
        assert!(!fixture.cancel(&first).over);
        fixture.answer(copy);
        let late = fixture.ask(&first);
        assert!(fixture.clipboard.has_source());
        let current = fixture.ask(&second);
        fixture.dispatch();

        assert_eq!(read(queued), b"first copy");
        assert_eq!(read(current), b"second copy");
        assert_eq!(read(late), b"", "the old source served a different copy");
        assert!(fixture.cancel(&second).over);
        assert!(!fixture.clipboard.has_source());
        assert!(read(fixture.ask(&second)).is_empty());
    }

    /// A copy the compositor refuses is told so, and leaves the one before it
    /// on the clipboard, to be pasted and taken off. What waited to know goes
    /// on then, though a later copy still has no answer. One that something
    /// else took the place of before its answer came isn't said to be there
    /// either.
    #[test]
    fn a_refused_copy_leaves_the_one_before_it_to_be_pasted_and_withdrawn() {
        let mut fixture = Fixture::new();
        let [first, refused, lost] = fixture.sources.clone();
        let copy = fixture.copy(&first, "first");
        fixture.answer(copy);

        let copy = fixture.copy(&refused, "refused");
        fixture.clipboard.after_copies(Box::new(|_| ()));
        let later = fixture.copy(&lost, "lost");
        assert!(fixture.clipboard.wait_over().is_empty(), "nothing waits for the answer");
        assert!(!fixture.cancel(&refused).over);
        fixture.answer(copy);
        assert_eq!(*fixture.told.borrow(), [("first".to_owned(), true), ("refused".to_owned(), false)]);
        assert_eq!(fixture.clipboard.wait_over().len(), 1, "held up by a copy asked for later");
        let item = ClipboardItem::new_string("first".into());
        assert_eq!(fixture.clipboard.own().map(|w| w.item), Some(item.clone()));
        let pasted = fixture.ask(&first);
        fixture.dispatch();
        assert_eq!(read(pasted), b"first");
        assert!(fixture.clipboard.withdraw(&Withdrawal::Item(item)), "left on the clipboard past its time");

        assert!(fixture.cancel(&lost).over);
        fixture.answer(later);
        assert_eq!(fixture.told.borrow().last(), Some(&("lost".to_owned(), false)));
    }

    /// Where nothing says that a copy was refused, one is on the clipboard
    /// only if it was offered back. (Fault: a copy an app_server from before
    /// it said so had refused was called copied, and Quit waited for it for
    /// good.)
    #[test]
    fn a_copy_refused_without_a_word_is_known_by_its_offer() {
        let mut fixture = Fixture::new();
        let [taken, refused, _] = fixture.sources.clone();
        for (source, back) in [(taken, true), (refused, false)] {
            let copy = fixture.copy(&source, "copy");
            if back {
                let mut offer = DataOffer::new(WlDataOffer::inert(fixture.clipboard.connection.backend().downgrade()));
                offer.add_mime_type(fixture.clipboard.asked[0].selection.mime.clone());
                fixture.clipboard.set_offer(Some(offer));
            }
            let (_, told) = fixture.clipboard.answered(copy, false).unwrap();
            assert_eq!((told, source.is_alive()), (back, back));
            fixture.clipboard.withdraw(&Withdrawal::Item(ClipboardItem::new_string("copy".into())));
            assert!(!fixture.clipboard.has_source(), "Quit waits for a copy that is on no clipboard");
        }
    }

    #[test]
    fn an_older_timer_cannot_withdraw_an_identical_secret_copied_again() {
        let mut fixture = Fixture::new();
        let [first, second, _] = fixture.sources.clone();
        let make = || Written::new(ClipboardItem::new_string("example code".into()).and_data("x-kde-passwordManagerHint", &b"secret"[..]));
        let one = make();
        let earlier = Withdrawal::Write(one.id);
        let n1 = fixture.copy_written(&first, one, "first");
        fixture.answer(n1);
        let two = make();
        let later = Withdrawal::Write(two.id);
        let n2 = fixture.copy_written(&second, two, "second");
        fixture.cancel(&first);
        fixture.answer(n2);

        assert!(!fixture.clipboard.withdraw(&earlier), "the first timer claimed the second copy");
        assert!(second.is_alive());
        let current = fixture.ask(&second);
        fixture.dispatch();
        assert_eq!(read(current), b"example code");
        assert!(fixture.clipboard.withdraw(&later));
        assert!(!second.is_alive());
        assert!(!fixture.clipboard.has_source());
        assert!(!fixture.clipboard.withdraw(&later));
        assert!(read(fixture.ask(&second)).is_empty());
    }

    #[test]
    fn an_offer_larger_than_the_ceiling_is_rejected() {
        for (bytes, expected) in [(&b"four"[..], Ok(b"four".to_vec())), (&b"five!"[..], Err(ReadError::TooLarge))] {
            let own = ClipboardItem::new_data("image/png", bytes);
            assert_eq!(own.bytes_for_at_most("image/png", 4), expected);
            let mut pipe = Pipe::new().unwrap();
            pipe.write.write_all(bytes).unwrap();
            drop(pipe.write);
            let hang_guard = std::time::Duration::from_secs(75);
            assert_eq!(read_within(pipe.read, hang_guard, 4), expected);
        }
    }
}

use std::{
    fs::File,
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
};

use calloop::{LoopHandle, PostAction};
use filedescriptor::Pipe;
use wayland_client::{
    Connection,
    protocol::{wl_data_offer::WlDataOffer, wl_data_source::WlDataSource},
};

use crate::{ClipboardItem, WaylandClientStatePtr, clipboard::ReadError};

/// Text mime types that we'll offer to other programs.
pub(crate) use crate::clipboard::TEXT_TYPES as TEXT_MIME_TYPES;
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, WaylandClientStatePtr>,
    self_mime: String,

    // Internal clipboard
    selection: Option<Selection>,

    // External clipboard
    cached_read: Option<ClipboardItem>,
    current_offer: Option<DataOffer<WlDataOffer>>,
}

struct Selection {
    source: WlDataSource,
    item: ClipboardItem,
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
        Self { connection, loop_handle, self_mime: format!("pid/{}", std::process::id()), selection: None, cached_read: None, current_offer: None }
    }

    pub fn set(&mut self, source: WlDataSource, item: ClipboardItem) {
        self.selection = Some(Selection { source, item });
    }

    pub fn has_source(&self) -> bool {
        self.selection.is_some()
    }

    fn item(&self) -> Option<&ClipboardItem> {
        self.selection.as_ref().map(|selection| &selection.item)
    }

    pub fn set_offer(&mut self, data_offer: Option<DataOffer<WlDataOffer>>) {
        self.cached_read = None;
        self.current_offer = data_offer;
    }

    pub fn self_mime(&self) -> String {
        self.self_mime.clone()
    }

    /// Olo: what's on the clipboard if it's ours (as `read` gives it then).
    pub fn own(&self) -> Option<ClipboardItem> {
        self.current_offer.as_ref().filter(|o| o.has_mime_type(&self.self_mime)).and_then(|_| self.item().cloned())
    }

    /// Olo: whether the clipboard is still ours, holding `item`.
    pub fn holds(&self, item: &ClipboardItem) -> bool {
        self.current_offer.as_ref().is_some_and(|o| o.has_mime_type(&self.self_mime)) && self.contents_are(item)
    }

    /// Olo: whether what we last put on the clipboard is `item` (with no
    /// window, no offer of our own comes back to say it's still there).
    pub fn contents_are(&self, item: &ClipboardItem) -> bool {
        self.item() == Some(item)
    }

    /// Takes away this program's current copy and destroys its source.
    pub fn forget(&mut self) {
        if let Some(selection) = self.selection.take() {
            selection.source.destroy();
        }
        self.cached_read = None;
    }

    /// Retires the cancelled source and says whether it was the current copy.
    pub fn cancelled(&mut self, source: &WlDataSource) -> bool {
        if self.selection.as_ref().is_some_and(|selection| &selection.source == source) {
            self.forget();
            true
        } else {
            source.destroy();
            false
        }
    }

    pub fn send(&self, source: &WlDataSource, mime_type: String, fd: OwnedFd) {
        // After a replacement, a pending Send for the old source closes its pipe.
        let selection = self.selection.as_ref().filter(|selection| &selection.source == source);
        if let Some(bytes) = selection.and_then(|selection| selection.item.bytes_for(&mime_type)) {
            self.send_internal(fd, bytes);
        }
    }

    /// Olo: the types what's on the clipboard is offered as (ours: what
    /// we put on it).
    pub fn types(&self) -> Vec<String> {
        let Some(offer) = self.current_offer.as_ref() else {
            return Vec::new();
        };
        if offer.has_mime_type(&self.self_mime) {
            return self.item().map(|c| c.mime_types(&TEXT_MIME_TYPES)).unwrap_or_default();
        }
        offer.mime_types().iter().filter(|t| !t.starts_with("pid/")).cloned().collect()
    }

    /// Olo: asks for the clipboard as `mime`: ours at once, else a read
    /// of the pipe the other program writes it to, for a worker (a
    /// program that never finishes writing is given up on after a few
    /// seconds, not waited for on the UI thread).
    pub fn receive(&self, mime: &str, max_bytes: usize) -> Option<crate::ClipboardReceipt> {
        let offer = self.current_offer.as_ref()?;
        if offer.has_mime_type(&self.self_mime) {
            return Some(crate::ClipboardReceipt::Ready(self.item()?.bytes_for_at_most(mime, max_bytes)));
        }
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
        self.send_internal(fd, bytes);
    }

    fn send_internal(&self, fd: OwnedFd, bytes: Vec<u8>) {
        let mut written = 0;
        self.loop_handle
            .insert_source(calloop::generic::Generic::new(File::from(fd), calloop::Interest::WRITE, calloop::Mode::Level), move |_, file, _| {
                let mut file = unsafe { file.get_mut() };
                loop {
                    match file.write(&bytes[written..]) {
                        Ok(n) if written + n == bytes.len() => {
                            written += n;
                            break Ok(PostAction::Remove);
                        }
                        Ok(n) => written += n,
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            break Ok(PostAction::Continue);
                        }
                        Err(_) => break Ok(PostAction::Remove),
                    }
                }
            })
            .unwrap();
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
    use std::{io::Read as _, os::unix::net::UnixStream, time::Duration};
    use wayland_client::{Proxy as _, protocol::wl_data_device_manager::WlDataDeviceManager};

    struct Fixture {
        clipboard: Clipboard,
        event_loop: calloop::EventLoop<'static, WaylandClientStatePtr>,
        sources: [WlDataSource; 2],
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
            let sources = [manager.create_data_source(&handle, ()), manager.create_data_source(&handle, ())];
            let event_loop = calloop::EventLoop::try_new().unwrap();
            let clipboard = Clipboard::new(connection, event_loop.handle());
            Self { clipboard, event_loop, sources, _peer: peer }
        }

        fn ask(&self, source: &WlDataSource) -> UnixStream {
            let (reader, writer) = UnixStream::pair().unwrap();
            reader.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            self.clipboard.send(source, "text/plain".into(), writer.into());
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
    fn a_late_send_closes_while_the_original_write_and_current_source_keep_their_bytes() {
        let mut fixture = Fixture::new();
        let [first, second] = fixture.sources.clone();

        fixture.clipboard.set(first.clone(), ClipboardItem::new_string("first copy".into()));
        let queued = fixture.ask(&first);
        fixture.clipboard.set(second.clone(), ClipboardItem::new_string("second copy".into()));
        let late = fixture.ask(&first);
        assert!(!fixture.clipboard.cancelled(&first));
        assert!(fixture.clipboard.has_source());
        let current = fixture.ask(&second);
        fixture.dispatch();

        assert_eq!(read(queued), b"first copy");
        assert_eq!(read(current), b"second copy");
        assert_eq!(read(late), b"", "the old source served a different copy");
        assert!(fixture.clipboard.cancelled(&second));
        assert!(!fixture.clipboard.has_source());
        assert!(read(fixture.ask(&second)).is_empty());
    }

    #[test]
    fn withdrawal_retires_the_source_and_drops_its_payload() {
        let mut fixture = Fixture::new();
        let source = fixture.sources[0].clone();
        let item = ClipboardItem::new_string("copy to withdraw".into());
        fixture.clipboard.set(source.clone(), item.clone());
        assert!(fixture.clipboard.contents_are(&item));

        fixture.clipboard.forget();

        assert!(!source.is_alive());
        assert!(!fixture.clipboard.has_source());
        assert!(!fixture.clipboard.contents_are(&item));
        assert!(read(fixture.ask(&source)).is_empty());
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

//! Text copied on either side, pasted on the other: only while the
//! session is open (never while it's locked) and Preferences shares the
//! clipboard, which takes effect at once, both ways. Files and pictures
//! stay where they were copied, and are never read. The login screen has
//! none: the clipboard followed is the person's session's, on its own
//! display, from when the device is in it.
//!
//! Each connection's clipboard work (following the session's clipboard,
//! putting the device's text on it, converting text for the device)
//! runs on two threads of its own, one for the device's
//! text and one for the rest: RDP's handlers hand them jobs and never
//! wait, and a display slow to take the device's text holds up nothing
//! else. Nothing that outlives a handler holds the Session, so all of it
//! ends with the connection.

use std::sync::{Arc, Condvar, Mutex, Weak, mpsc as std_mpsc};

use ironrdp_cliprdr::{
    backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory},
    pdu::{ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse},
};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use olo_kit_base::clipboard;
use tokio::sync::{mpsc, watch};

use crate::session::{Place, Session};

/// The most text taken from the device at once, or read here to offer it.
const MOST: usize = 4 << 20;
/// The device's texts put on the session's clipboard and not yet seen
/// coming back, at most.
const ECHOES: usize = 4;
const UNICODE: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
const TEXT: ClipboardFormatId = ClipboardFormatId::CF_TEXT;

pub struct Clipboard {
    pub session: Arc<Session>,
}

impl ServerEventSender for Clipboard {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        *self.session.events.lock().unwrap() = Some(sender);
    }
}

impl CliprdrBackendFactory for Clipboard {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(Backend { session: Arc::clone(&self.session), shared: Arc::default(), requested: None, waiting: None, jobs: None, puts: None, follower: None })
    }
}

impl CliprdrServerFactory for Clipboard {}

/// What both sides last copied, as text.
#[derive(Default)]
struct Shared {
    /// The text copied in the session now, while its clipboard is
    /// followed (None: what's copied has none, or nothing is).
    here: Option<String>,
    /// The device's texts put on the session's clipboard lately, oldest
    /// first: when the session says one was copied, it isn't offered
    /// back. Anything else copied ends them.
    echoes: Vec<String>,
    /// The device's clipboard holds what was offered from here, until
    /// the device copies something of its own.
    offered: bool,
    /// Each copy on either side supersedes any text still in transit.
    copied: watch::Sender<()>,
    /// Which following of the session's clipboard this is: what an
    /// earlier one says late is ignored.
    following: u64,
    /// Whether this watch has reported the desktop's initial selection.
    initial_reported: bool,
}

/// What the clipboard thread is asked to do.
enum Job {
    /// Follow the clipboard of the session on this display (None inside:
    /// `WAYLAND_DISPLAY`'s), or stop following it (None).
    Follow(Option<Option<String>>),
    /// The device asked for the text: answer it.
    Answer(Request),
}

/// The device's text on its way to the session's clipboard, on a thread
/// of its own: only the newest waits (one before it would be copied over
/// at once), so what waits is one text at most beside the one going on.
#[derive(Default)]
struct Puts {
    next: Mutex<Next>,
    came: Condvar,
}

#[derive(Default)]
struct Next {
    put: Option<Put>,
    /// The handler has gone: the thread ends.
    closed: bool,
}

impl Puts {
    fn give(&self, put: Put) {
        self.next.lock().unwrap().put = Some(put);
        self.came.notify_one();
    }

    fn close(&self) {
        self.next.lock().unwrap().closed = true;
        self.came.notify_one();
    }

    /// The next text to put; None once the handler has gone.
    fn next(&self) -> Option<Put> {
        let mut next = self.next.lock().unwrap();
        loop {
            if next.closed {
                return None;
            }
            if let Some(put) = next.put.take() {
                return Some(put);
            }
            next = self.came.wait(next).unwrap();
        }
    }
}

/// A format data response carries neither a request ID nor a format.
struct Request {
    format: ClipboardFormatId,
    /// The device also offered CF_TEXT for this Unicode copy.
    fallback: bool,
    since: Since,
}

/// The device's text as it came, for conversion on the clipboard thread.
struct Put {
    data: Vec<u8>,
    request: Request,
    /// The display of the session it was copied for.
    display: Option<String>,
}

impl Put {
    fn text(&self) -> Option<String> {
        if self.request.format == UNICODE {
            return Some(utf16_text(&self.data));
        }
        // CF_TEXT has no code page here. Only ASCII is unambiguous.
        let bytes = self.data.split(|b| *b == 0).next()?;
        std::str::from_utf8(bytes).ok().filter(|text| text.is_ascii()).map(str::to_owned)
    }
}

/// The box, lock, desktop and copy must stay the same from the request
/// through the paste. Unticking and ticking the box counts as a change.
struct Since {
    ticked: watch::Receiver<bool>,
    locked: watch::Receiver<bool>,
    place: watch::Receiver<Place>,
    copied: watch::Receiver<()>,
}

impl Since {
    fn now(session: &Session, shared: &Shared) -> Since {
        Since { ticked: session.clipboard.subscribe(), locked: session.locked.subscribe(), place: session.place.subscribe(), copied: shared.copied.subscribe() }
    }

    fn still_open(&self, session: &Session) -> bool {
        session.clipboard_open()
            && matches!(*self.place.borrow(), Place::Desktop(_))
            && [self.ticked.has_changed(), self.locked.has_changed(), self.place.has_changed(), self.copied.has_changed()].into_iter().all(|changed| matches!(changed, Ok(false)))
    }
}

struct Backend {
    session: Arc<Session>,
    shared: Arc<Mutex<Shared>>,
    /// Ask for one format at a time so each reply has a known encoding.
    /// If the device copies again, only the newest offer waits.
    requested: Option<Request>,
    waiting: Option<Request>,
    /// The connection's clipboard thread, once the channel is ready.
    jobs: Option<std_mpsc::Sender<Job>>,
    /// The thread that puts the device's text on the session's clipboard.
    puts: Option<Arc<Puts>>,
    /// What tells the thread where the device is and what the box says.
    follower: Option<tokio::task::JoinHandle<()>>,
}

impl Backend {
    fn request(&mut self, request: Request) {
        if !request.since.still_open(&self.session) {
            return;
        }
        if self.requested.is_some() {
            self.waiting = Some(request);
        } else if self.session.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiatePaste(request.format))) {
            self.requested = Some(request);
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        // (The clipboard thread ends once its last job sender, this one's
        // or the follower's, has gone.)
        if let Some(f) = self.follower.take() {
            f.abort();
        }
        if let Some(p) = &self.puts {
            p.close();
        }
    }
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Remote Desktop's clipboard")
    }
}

ironrdp_core::impl_as_any!(Backend);

/// Tell the device there is text to paste, if there is and the clipboard
/// is open. A device that holds what was offered before, when nothing with
/// text is copied any more (copied while the session was locked), is told
/// there's nothing to paste.
fn offer(session: &Session, shared: &Mutex<Shared>) {
    let mut s = shared.lock().unwrap();
    if session.clipboard_open() {
        tell(session, &mut s);
    }
}

/// [`offer`]'s word to the device, while the clipboard is open.
fn tell(session: &Session, s: &mut Shared) {
    let formats = match (&s.here, s.offered) {
        (Some(text), _) => {
            let mut formats = vec![ClipboardFormat::new(UNICODE)];
            if text.is_ascii() {
                formats.push(ClipboardFormat::new(TEXT));
            }
            formats
        }
        (None, true) => Vec::new(),
        (None, false) => return,
    };
    s.offered = !formats.is_empty();
    session.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(formats)));
}

/// What the session's clipboard says was copied (None: nothing with
/// text), from the watch's thread, in following number `following`:
/// offered to the device while the clipboard is open. When nothing with
/// text is copied any more, a device that holds what was offered is told
/// there's nothing to paste.
fn copied(session: &Weak<Session>, shared: &Mutex<Shared>, following: u64, text: Option<String>) {
    let Some(session) = session.upgrade() else { return };
    let mut s = shared.lock().unwrap();
    if s.following != following {
        return;
    }
    if !s.initial_reported {
        s.initial_reported = true;
        // The desktop can report its empty clipboard after we requested
        // the device's text. Only a later copy should cancel that request.
        if text.is_none() && !s.offered {
            return;
        }
    }
    // (The device's own text, coming back: not offered to it again, and
    // the ones put before it are past.)
    if let Some(at) = s.echoes.iter().position(|e| Some(e) == text.as_ref()) {
        s.echoes.drain(..=at);
        s.here = None;
        return;
    }
    s.echoes.clear();
    s.copied.send_replace(());
    s.here = text;
    if session.clipboard_open() {
        tell(&session, &mut s);
    }
}

/// What tells the clipboard thread where to follow: the session's
/// display while the device is in it and the box is ticked. Each time
/// the session opens, what's copied there is offered again. It holds no
/// Session: it ends with it, or with the handler.
fn follow(session: &Arc<Session>, shared: &Arc<Mutex<Shared>>, jobs: std_mpsc::Sender<Job>) -> Option<tokio::task::JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let (mut place, mut ticked, mut locked) = (session.place.subscribe(), session.clipboard.subscribe(), session.locked.subscribe());
    let (session, shared) = (Arc::downgrade(session), Arc::clone(shared));
    Some(runtime.spawn(async move {
        let mut following = None;
        loop {
            let want = match (&*place.borrow_and_update(), *ticked.borrow_and_update()) {
                (Place::Desktop(display), true) => Some(display.clone()),
                _ => None,
            };
            if want != following {
                following.clone_from(&want);
                if jobs.send(Job::Follow(want)).is_err() {
                    return;
                }
            }
            tokio::select! {
                r = place.changed() => if r.is_err() { return },
                r = ticked.changed() => if r.is_err() { return },
                r = locked.changed() => {
                    if r.is_err() {
                        return;
                    }
                    if !*locked.borrow_and_update()
                        && let Some(session) = session.upgrade()
                    {
                        offer(&session, &shared);
                    }
                }
            }
        }
    }))
}

/// The connection's clipboard thread: each job in turn, until the
/// connection's handlers have gone.
fn work(jobs: &std_mpsc::Receiver<Job>, session: &Weak<Session>, shared: &Arc<Mutex<Shared>>) {
    // (Dropped, the session's clipboard is no longer followed.)
    let mut watch: Option<clipboard::Watch> = None;
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Follow(to) => {
                watch = None;
                let (following, tell_device) = {
                    let mut s = shared.lock().unwrap();
                    s.following += 1;
                    s.initial_reported = false;
                    s.here = None;
                    s.echoes.clear();
                    // (No longer shared while the device's clipboard
                    // holds what was offered: it's told there's nothing.)
                    (s.following, to.is_none() && std::mem::take(&mut s.offered))
                };
                if tell_device && let Some(session) = session.upgrade() {
                    session.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(Vec::new())));
                }
                if let Some(d) = to {
                    let (session, shared) = (session.clone(), Arc::clone(shared));
                    match clipboard::watch_text(d.as_deref(), true, MOST, move |text| copied(&session, &shared, following, text)) {
                        Ok(w) => watch = Some(w),
                        Err(e) => eprintln!("olo-remote-desktop: the clipboard can't be followed: {e}"),
                    }
                }
            }
            Job::Answer(request) => answer(session, shared, &request),
        }
    }
    drop(watch);
}

/// Answer in the format the device requested while the offer still holds.
fn answer(session: &Weak<Session>, shared: &Mutex<Shared>, request: &Request) {
    let Some(session) = session.upgrade() else { return };
    let text = {
        let s = shared.lock().unwrap();
        s.here.as_ref().filter(|_| matches!(request.format, UNICODE | TEXT) && s.offered && request.since.still_open(&session)).cloned()
    };
    let response = match text.as_deref() {
        Some(text) if request.format == UNICODE => OwnedFormatDataResponse::new_unicode_string(text),
        Some(text) if request.format == TEXT && text.is_ascii() => OwnedFormatDataResponse::new_string(text),
        _ => OwnedFormatDataResponse::new_error(),
    };
    let response = if request.since.still_open(&session) { response } else { OwnedFormatDataResponse::new_error() };
    session.send(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(response)));
}

/// UTF-16LE text, up to its first NUL (a lone surrogate replaced).
fn utf16_text(data: &[u8]) -> String {
    let units = data.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).take_while(|u| *u != 0);
    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

/// The device's text on the session's clipboard, each in turn, until the
/// handler has gone.
fn putting(puts: &Puts, session: &Weak<Session>, shared: &Mutex<Shared>) {
    while let Some(p) = puts.next() {
        put(session, shared, &p);
    }
}

/// The device's text on the session's clipboard on its display, while
/// the same copy is current. Check again once the display is ready
/// and after copying there so a change can still withdraw the text.
fn put(session: &Weak<Session>, shared: &Mutex<Shared>, put: &Put) {
    let Some(text) = put.text() else { return };
    let open = || session.upgrade().is_some_and(|s| put.request.since.still_open(&s));
    if !open() {
        return;
    }
    {
        let mut s = shared.lock().unwrap();
        s.echoes.push(text.clone());
        if s.echoes.len() > ECHOES {
            s.echoes.remove(0);
        }
    }
    let why = match clipboard::hold_on_while(put.display.as_deref(), clipboard::text(&text), open) {
        Ok(Some(held)) if open() => return held.keep(),
        Ok(_) => None,
        Err(e) => Some(e),
    };
    // (Never copied, or taken off again: it can't come back.)
    let mut s = shared.lock().unwrap();
    if let Some(at) = s.echoes.iter().rposition(|t| *t == text) {
        s.echoes.remove(at);
    }
    if let Some(e) = why {
        eprintln!("olo-remote-desktop: the device's text can't be put on the clipboard: {e}");
    }
}

impl CliprdrBackend for Backend {
    fn max_message_size(&self) -> Option<usize> {
        Some(MOST)
    }

    fn temporary_directory(&self) -> &str {
        // (No files are ever taken.)
        "/nonexistent"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }

    fn on_ready(&mut self) {
        if self.jobs.is_some() {
            return;
        }
        let (tx, rx) = std_mpsc::channel();
        let (session, shared) = (Arc::downgrade(&self.session), Arc::clone(&self.shared));
        if let Err(e) = std::thread::Builder::new().name("rd-clipboard".into()).spawn(move || work(&rx, &session, &shared)) {
            eprintln!("olo-remote-desktop: the clipboard can't be shared: {e}");
            return;
        }
        let puts = Arc::new(Puts::default());
        let (session, shared, putter) = (Arc::downgrade(&self.session), Arc::clone(&self.shared), Arc::clone(&puts));
        match std::thread::Builder::new().name("rd-clipboard-put".into()).spawn(move || putting(&putter, &session, &shared)) {
            Ok(_) => self.puts = Some(puts),
            Err(e) => eprintln!("olo-remote-desktop: the device's text can't be put on the clipboard: {e}"),
        }
        self.follower = follow(&self.session, &self.shared, tx.clone());
        self.jobs = Some(tx);
    }

    fn on_request_format_list(&mut self) {
        offer(&self.session, &self.shared);
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        self.waiting = None;
        let mut s = self.shared.lock().unwrap();
        s.offered = false;
        s.copied.send_replace(());
        let offers = |id| formats.iter().any(|f| f.id() == id);
        let (format, fallback) = match (offers(UNICODE), offers(TEXT)) {
            (true, text) => (UNICODE, text),
            (false, true) => (TEXT, false),
            (false, false) => return,
        };
        let since = Since::now(&self.session, &s);
        drop(s);
        self.request(Request { format, fallback, since });
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        // Replies carry no request ID. Queue refusals behind earlier
        // requests so the client gets every reply in the right order.
        if let Some(jobs) = &self.jobs {
            let since = Since::now(&self.session, &self.shared.lock().unwrap());
            if jobs.send(Job::Answer(Request { format: request.format, fallback: false, since })).is_ok() {
                return;
            }
        }
        self.session.send(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_error())));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some(request) = self.requested.take() else { return };
        if let Some(newer) = self.waiting.take() {
            self.request(newer);
            return;
        }
        if !request.since.still_open(&self.session) || response.data().len() > MOST {
            return;
        }
        if response.is_error() {
            // A device may fail to supply a format it advertised. Keep
            // the original copy's lifetime for the one remaining format.
            if request.fallback {
                self.request(Request { format: TEXT, fallback: false, since: request.since });
            }
            return;
        }
        let Place::Desktop(display) = request.since.place.borrow().clone() else { return };
        if let Some(puts) = &self.puts {
            puts.give(Put { data: response.data().to_vec(), request, display });
        }
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}

    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_cliprdr::{
        CliprdrServer,
        pdu::{Capabilities, ClipboardPdu, ClipboardProtocolVersion, FormatList, FormatListResponse},
    };
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_svc::{SvcMessage, SvcProcessor};
    use olo_protocol::remote_desktop::Device;

    /// Run the server's clipboard channel in memory. Intercept the two ends
    /// of the desktop clipboard before the runtime can start its watcher.
    struct Link {
        session: Arc<Session>,
        server: CliprdrServer,
        events: mpsc::UnboundedReceiver<ServerEvent>,
        puts: Arc<Puts>,
        long_names: bool,
    }

    impl Link {
        fn open(long_names: bool) -> Self {
            let session = Session::new(Device { name: "test".into(), network: "Ethernet".into() }, false, true).unwrap();
            session.place.send_replace(Place::Desktop(Some("/nonexistent/olo-rd-test".into())));
            let (tx, events) = mpsc::unbounded_channel();
            let mut clipboard = Clipboard { session: Arc::clone(&session) };
            clipboard.set_sender(tx);
            let mut server = CliprdrServer::new(clipboard.build_cliprdr_backend());
            server.start().unwrap();
            let mut flags = ClipboardGeneralCapabilityFlags::empty();
            flags.set(ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES, long_names);
            let caps = Capabilities::new(ClipboardProtocolVersion::V2, flags);
            server.process(&encode_vec(&ClipboardPdu::Capabilities(caps)).unwrap()).unwrap();
            let mut link = Self { session, server, events, puts: Arc::default(), long_names };
            link.announce(&[UNICODE]);
            assert!(link.server.is_ready());
            assert!(link.events.try_recv().is_err(), "asked for text while locked");
            let backend = link.server.downcast_backend_mut::<Backend>().unwrap();
            backend.follower.take().unwrap().abort();
            backend.puts.replace(Arc::clone(&link.puts)).unwrap().close();
            link.session.locked.send_replace(false);
            link
        }

        fn announce(&mut self, formats: &[ClipboardFormatId]) {
            let formats: Vec<_> = formats.iter().copied().map(ClipboardFormat::new).collect();
            let list = FormatList::new_unicode(&formats, self.long_names).unwrap();
            let ack = self.server.process(&encode_vec(&ClipboardPdu::FormatList(list)).unwrap()).unwrap();
            assert_eq!(ack[0].encode_unframed_pdu().unwrap(), encode_vec(&ClipboardPdu::FormatListResponse(FormatListResponse::Ok)).unwrap());
        }

        fn copy_there(&mut self, formats: &[ClipboardFormatId], format: ClipboardFormatId) {
            self.announce(formats);
            self.expect_request(format);
        }

        fn expect_request(&mut self, format: ClipboardFormatId) {
            let Ok(ServerEvent::Clipboard(ClipboardMessage::SendInitiatePaste(id))) = self.events.try_recv() else {
                panic!("no request for the device's {format:?} text");
            };
            let request: Vec<SvcMessage> = self.server.initiate_paste(id).unwrap().into();
            assert_eq!(request[0].encode_unframed_pdu().unwrap(), encode_vec(&ClipboardPdu::FormatDataRequest(FormatDataRequest { format })).unwrap());
        }

        fn reply(&mut self, response: OwnedFormatDataResponse) -> Option<String> {
            self.server.process(&encode_vec(&ClipboardPdu::FormatDataResponse(response)).unwrap()).unwrap();
            self.puts.next.lock().unwrap().put.take().and_then(|p| p.text())
        }

        fn desktop_selection(&self, text: Option<&str>) {
            let backend = self.server.downcast_backend::<Backend>().unwrap();
            copied(&Arc::downgrade(&self.session), &backend.shared, 0, text.map(str::to_owned));
        }

        fn copy_here(&mut self, text: &str) -> Vec<ClipboardFormatId> {
            self.desktop_selection(Some(text));
            let Ok(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(formats))) = self.events.try_recv() else {
                panic!("the desktop didn't offer the copied text");
            };
            let list: Vec<SvcMessage> = self.server.initiate_copy(&formats).unwrap().into();
            let bytes = list[0].encode_unframed_pdu().unwrap();
            let ClipboardPdu::FormatList(list) = decode(&bytes).unwrap() else { panic!("no format list") };
            self.server.process(&encode_vec(&ClipboardPdu::FormatListResponse(FormatListResponse::Ok)).unwrap()).unwrap();
            list.get_formats(self.long_names).unwrap().iter().map(ClipboardFormat::id).collect()
        }

        async fn paste_there(&mut self, format: ClipboardFormatId, expected: OwnedFormatDataResponse) {
            let request = ClipboardPdu::FormatDataRequest(FormatDataRequest { format });
            self.server.process(&encode_vec(&request).unwrap()).unwrap();
            self.expect_answer(expected).await;
        }

        async fn expect_answer(&mut self, expected: OwnedFormatDataResponse) {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), self.events.recv()).await.unwrap();
            let Some(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(reply))) = event else { panic!("no reply") };
            let response: Vec<SvcMessage> = self.server.submit_format_data(reply).unwrap().into();
            assert_eq!(response[0].encode_unframed_pdu().unwrap(), encode_vec(&ClipboardPdu::FormatDataResponse(expected)).unwrap());
        }
    }

    #[tokio::test]
    async fn discovering_an_empty_clipboard_does_not_cancel_the_devices_first_copy() {
        let mut link = Link::open(true);
        // The device offers text as the desktop opens. Its reply arrives
        // after the new clipboard watch reports the initial empty selection.
        link.copy_there(&[UNICODE], UNICODE);
        link.desktop_selection(None);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("hello")).as_deref(), Some("hello"));

        // A later selection without text, such as a picture copied on
        // the desktop, still supersedes a pending reply.
        link.copy_there(&[UNICODE], UNICODE);
        link.desktop_selection(None);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("old")), None);
    }

    #[tokio::test]
    async fn unicode_pastes_both_ways_after_the_device_repeats_its_offer_on_unlock() {
        for long_names in [true, false] {
            let mut link = Link::open(long_names);
            link.copy_there(&[UNICODE], UNICODE);
            assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("色 🐟")).as_deref(), Some("色 🐟"));
            link.copy_there(&[TEXT, UNICODE], UNICODE);
            assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("雪")).as_deref(), Some("雪"));
            assert_eq!(link.copy_here("週末"), [UNICODE]);
            link.paste_there(UNICODE, OwnedFormatDataResponse::new_unicode_string("週末")).await;
            link.paste_there(TEXT, OwnedFormatDataResponse::new_error()).await;
        }
    }

    #[tokio::test]
    async fn a_late_reply_cannot_cross_a_change_in_clipboard_sharing() {
        let mut link = Link::open(true);
        link.copy_there(&[UNICODE], UNICODE);
        link.session.follow(false, false);
        link.session.follow(false, true);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("old")), None);
        link.copy_there(&[UNICODE], UNICODE);
        link.session.locked.send_replace(true);
        link.session.locked.send_replace(false);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("before lock")), None);
        link.copy_there(&[UNICODE], UNICODE);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("new")).as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn rapid_copies_paste_only_the_newest_offer_in_its_own_format() {
        let mut link = Link::open(true);
        link.copy_there(&[UNICODE], UNICODE);
        link.announce(&[UNICODE]);
        link.announce(&[TEXT]);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("old")), None);
        link.expect_request(TEXT);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_string("new")).as_deref(), Some("new"));
        link.copy_there(&[TEXT], TEXT);
        link.announce(&[]);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_string("cleared")), None);
        assert!(link.events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_late_reply_cannot_replace_a_new_copy_on_the_desktop() {
        let mut link = Link::open(true);
        link.copy_there(&[UNICODE], UNICODE);
        link.copy_here("new");
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("old")), None);
        link.paste_there(UNICODE, OwnedFormatDataResponse::new_unicode_string("new")).await;
    }

    #[tokio::test]
    async fn a_device_offering_only_plain_text_can_copy_ascii() {
        let mut link = Link::open(false);
        link.copy_there(&[TEXT], TEXT);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_string("a line")).as_deref(), Some("a line"));
        link.copy_there(&[TEXT], TEXT);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_data(vec![0xe9, 0])), None);
    }

    #[tokio::test]
    async fn a_failed_unicode_copy_tries_plain_text_only_for_the_same_offer() {
        let mut link = Link::open(true);
        link.copy_there(&[TEXT, UNICODE], UNICODE);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_error()), None);
        link.expect_request(TEXT);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_string("hello")).as_deref(), Some("hello"));

        link.copy_there(&[UNICODE], UNICODE);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_error()), None);
        assert!(link.events.try_recv().is_err(), "asked for a format the device did not offer");

        link.copy_there(&[UNICODE, TEXT], UNICODE);
        link.copy_here("newer");
        assert_eq!(link.reply(OwnedFormatDataResponse::new_error()), None);
        assert!(link.events.try_recv().is_err(), "retried a superseded copy");
        link.paste_there(UNICODE, OwnedFormatDataResponse::new_unicode_string("newer")).await;
    }

    #[tokio::test]
    async fn a_refusal_cannot_overtake_the_text_requested_first() {
        let mut link = Link::open(true);
        link.copy_here("winter");

        // Let the client ask for the text and its locale before the
        // clipboard thread runs. Olo has the text alone.
        let (send, jobs) = std_mpsc::channel();
        link.server.downcast_backend_mut::<Backend>().unwrap().jobs = Some(send);
        for format in [UNICODE, ClipboardFormatId::CF_LOCALE] {
            let request = ClipboardPdu::FormatDataRequest(FormatDataRequest { format });
            link.server.process(&encode_vec(&request).unwrap()).unwrap();
        }
        let backend = link.server.downcast_backend_mut::<Backend>().unwrap();
        backend.jobs = None;
        work(&jobs, &Arc::downgrade(&link.session), &backend.shared);

        link.expect_answer(OwnedFormatDataResponse::new_unicode_string("winter")).await;
        link.expect_answer(OwnedFormatDataResponse::new_error()).await;
    }

    #[tokio::test]
    async fn a_device_requesting_only_plain_text_can_paste_ascii() {
        let mut link = Link::open(false);
        let formats = link.copy_here("a line");
        assert!(formats.contains(&TEXT));
        assert!(formats.contains(&UNICODE));
        link.paste_there(TEXT, OwnedFormatDataResponse::new_string("a line")).await;
    }

    /// Invariant 9. Unticking the box stops both directions at once.
    #[tokio::test]
    async fn unticking_the_box_stops_the_clipboard_at_once() {
        let mut link = Link::open(true);
        link.copy_there(&[UNICODE], UNICODE);
        assert_eq!(link.reply(OwnedFormatDataResponse::new_unicode_string("device")).as_deref(), Some("device"));
        link.copy_here("desktop");
        link.session.follow(false, false);
        for format in [UNICODE, TEXT] {
            link.paste_there(format, OwnedFormatDataResponse::new_error()).await;
            link.announce(&[format]);
            assert!(link.events.try_recv().is_err(), "the device's text was asked for after the box was unticked");
        }
    }

    /// The device holds text offered from here as the session locks. When
    /// the clipboard is cleared meanwhile (or something without text is
    /// copied), the device is told there's nothing to paste as the session
    /// opens again. (Left with the old offer, it gets an error when it
    /// pastes.) (What the session's clipboard says is said here, as
    /// its watch would; the clipboard thread's jobs go unread.)
    #[test]
    fn what_was_cleared_while_locked_is_withdrawn_as_the_session_opens() {
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let session = Session::new(Device { name: "test".into(), network: "Ethernet".into() }, false, true).unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            *session.events.lock().unwrap() = Some(tx);
            session.locked.send_replace(false);
            session.place.send_replace(Place::Desktop(Some("/nonexistent/olo-rd-test".into())));
            let shared = Arc::<Mutex<Shared>>::default();
            let (jobs, _unread) = std_mpsc::channel();
            let _follower = follow(&session, &shared, jobs).unwrap();
            let weak = Arc::downgrade(&session);

            copied(&weak, &shared, 0, Some("from here".into()));
            assert!(
                matches!(events.try_recv(), Ok(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(f))) if f.iter().any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)),
                "the text here wasn't offered"
            );
            session.locked.send_replace(true);
            copied(&weak, &shared, 0, None);
            assert!(events.try_recv().is_err(), "the device heard of the clipboard while the session was locked");

            session.locked.send_replace(false);
            match tokio::time::timeout(HANG_GUARD, events.recv()).await {
                Ok(Some(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(formats)))) => assert!(formats.is_empty(), "something was offered with nothing to paste"),
                Ok(_) => panic!("not an offer"),
                Err(_) => panic!("hit the hang guard: the device kept the offer of what was cleared"),
            }
        });
    }
}

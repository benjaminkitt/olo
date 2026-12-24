//! Text copied on either side, pasted on the other: only while the
//! session is open (never while it's locked) and Preferences shares the
//! clipboard, which takes effect at once, both ways. Files and pictures
//! stay where they were copied, and are never read. The login screen has
//! none: the clipboard followed is the person's session's, on its own
//! display, from when the device is in it.
//!
//! Each connection's clipboard work (following the session's clipboard,
//! putting the device's text on it, turning text into the device's
//! UTF-16 and back) runs on two threads of its own, one for the device's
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
        Box::new(Backend { session: Arc::clone(&self.session), shared: Arc::default(), jobs: None, puts: None, follower: None })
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
    /// Which following of the session's clipboard this is: what an
    /// earlier one says late is ignored.
    following: u64,
}

/// What the clipboard thread is asked to do.
enum Job {
    /// Follow the clipboard of the session on this display (None inside:
    /// `WAYLAND_DISPLAY`'s), or stop following it (None).
    Follow(Option<Option<String>>),
    /// The device asked for the text: answer it.
    Answer,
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

/// The device's text, as it came (UTF-16), for the session's clipboard.
struct Put {
    utf16: Vec<u8>,
    /// The display of the session it was copied for.
    display: Option<String>,
    /// What it was copied under.
    since: Since,
}

/// The box, the lock and where the device is, as they were when the
/// device's text came: it goes on the session's clipboard only while
/// none has changed since (unticked and ticked again too).
struct Since {
    ticked: watch::Receiver<bool>,
    locked: watch::Receiver<bool>,
    place: watch::Receiver<Place>,
}

impl Since {
    fn now(session: &Session) -> Since {
        Since { ticked: session.clipboard.subscribe(), locked: session.locked.subscribe(), place: session.place.subscribe() }
    }

    fn holds(&self) -> bool {
        [self.ticked.has_changed(), self.locked.has_changed(), self.place.has_changed()].into_iter().all(|changed| matches!(changed, Ok(false)))
    }
}

struct Backend {
    session: Arc<Session>,
    shared: Arc<Mutex<Shared>>,
    /// The connection's clipboard thread, once the channel is ready.
    jobs: Option<std_mpsc::Sender<Job>>,
    /// The thread that puts the device's text on the session's clipboard.
    puts: Option<Arc<Puts>>,
    /// What tells the thread where the device is and what the box says.
    follower: Option<tokio::task::JoinHandle<()>>,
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
        (Some(_), _) => vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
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
    // (The device's own text, coming back: not offered to it again, and
    // the ones put before it are past.)
    if let Some(at) = s.echoes.iter().position(|e| Some(e) == text.as_ref()) {
        s.echoes.drain(..=at);
        s.here = None;
        return;
    }
    s.echoes.clear();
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
            Job::Answer => answer(session, shared),
        }
    }
    drop(watch);
}

/// The device asked for the text copied here: it gets it in UTF-16,
/// while the clipboard is open, or an error.
fn answer(session: &Weak<Session>, shared: &Mutex<Shared>) {
    let Some(session) = session.upgrade() else { return };
    let text = shared.lock().unwrap().here.clone().filter(|_| session.clipboard_open());
    let response = match text {
        Some(text) => OwnedFormatDataResponse::new_unicode_string(&text),
        None => OwnedFormatDataResponse::new_error(),
    };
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
/// the clipboard is open and as it was when the text came: looked at
/// again once the display has been reached, before it is copied there,
/// and after (then taken off again).
fn put(session: &Weak<Session>, shared: &Mutex<Shared>, put: &Put) {
    let text = utf16_text(&put.utf16);
    let open = || put.since.holds() && session.upgrade().is_some_and(|s| s.clipboard_open());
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
        // (The device's clipboard is its own again.)
        self.shared.lock().unwrap().offered = false;
        if self.session.clipboard_open() && formats.iter().any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT) {
            self.session.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT)));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        // (Answered on the clipboard thread; only text is ever offered.)
        if request.format == ClipboardFormatId::CF_UNICODETEXT
            && self.session.clipboard_open()
            && let Some(jobs) = &self.jobs
            && jobs.send(Job::Answer).is_ok()
        {
            return;
        }
        self.session.send(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_error())));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        // (Taken first: a change from here on is one since.)
        let since = Since::now(&self.session);
        if response.is_error() || !self.session.clipboard_open() || response.data().len() > MOST {
            return;
        }
        let Place::Desktop(display) = since.place.borrow().clone() else { return };
        if let Some(puts) = &self.puts {
            puts.give(Put { utf16: response.data().to_vec(), display, since });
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
    use olo_protocol::remote_desktop::Device;

    /// Invariant 9, and the box taking effect at once: while it's ticked
    /// and the session open, what the device copies is asked for; once
    /// it's unticked during the connection, nothing more is asked for and
    /// a request for the text here gets an error at once. (The session's
    /// display is one that isn't there: nothing here reads a real
    /// clipboard.)
    #[test]
    fn unticking_the_box_stops_the_clipboard_at_once() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let session = Session::new(Device { name: "test".into(), network: "Ethernet".into() }, false, true).unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            *session.events.lock().unwrap() = Some(tx);
            session.locked.send_replace(false);
            session.place.send_replace(Place::Desktop(Some("/nonexistent/olo-rd-test".into())));
            let mut backend = Clipboard { session: Arc::clone(&session) }.build_cliprdr_backend();
            backend.on_ready();
            let text = [ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)];

            backend.on_remote_copy(&text);
            assert!(
                matches!(events.try_recv(), Ok(ServerEvent::Clipboard(ClipboardMessage::SendInitiatePaste(f))) if f == ClipboardFormatId::CF_UNICODETEXT),
                "the device's text wasn't asked for while the box was ticked"
            );

            session.follow(false, false);
            backend.on_remote_copy(&text);
            assert!(events.try_recv().is_err(), "the device's text was asked for after the box was unticked");
            backend.on_format_data_request(FormatDataRequest { format: ClipboardFormatId::CF_UNICODETEXT });
            match events.try_recv() {
                Ok(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(r))) => assert!(r.is_error(), "the text here went to the device after the box was unticked"),
                _ => panic!("the device's request went unanswered"),
            }
        });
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

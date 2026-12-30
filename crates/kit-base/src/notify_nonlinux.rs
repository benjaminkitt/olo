//! Cross-platform desktop notifications for non-Linux targets (macOS ARM64).

#[cfg(not(target_os = "linux"))]
#[path = "notify/settings.rs"]
pub mod settings;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use olo_protocol::{CardSize, NoteLook, NoteStyle};

use crate::Proxy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NoteId(u64);

#[derive(Debug, Clone, PartialEq)]
pub enum NoteKind {
    Plain,
    Progress(Option<f32>),
    Urgent,
}

#[derive(Debug, Clone)]
pub struct Note {
    pub title: String,
    pub body: String,
    pub kind: NoteKind,
}

impl Note {
    pub fn new(title: impl Into<String>) -> Self {
        Self { title: title.into(), body: String::new(), kind: NoteKind::Plain }
    }
    pub fn on_output(self, _output: String) -> Self {
        self
    }
    pub fn progress(title: impl Into<String>, done: f32) -> Self {
        Self { title: title.into(), body: String::new(), kind: NoteKind::Progress(Some(done)) }
    }
    pub fn cue(self, _name: impl Into<String>, _volume: f32) -> Self {
        self
    }
    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into();
        self
    }
    pub fn urgent(mut self) -> Self {
        self.kind = NoteKind::Urgent;
        self
    }
    pub fn icon(self, _name: impl Into<String>) -> Self {
        self
    }
    pub fn action(self, _key: impl Into<String>, _label: impl Into<String>) -> Self {
        self
    }
    pub fn shows(self, _args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self
    }
    pub fn runs(self, _key: impl Into<String>, _args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self
    }
    pub fn accent(self, _rgb: impl Into<String>) -> Self {
        self
    }
    pub fn subtitle(self, _sub: impl Into<String>) -> Self {
        self
    }
    pub fn badge(self, _b: impl Into<String>) -> Self {
        self
    }
    pub fn field(self, _label: impl Into<String>, _val: impl Into<String>) -> Self {
        self
    }
    pub fn image(self, _path: impl Into<std::path::PathBuf>) -> Self {
        self
    }
    pub fn style(self, _s: NoteStyle) -> Self {
        self
    }
    pub fn size(self, _s: CardSize) -> Self {
        self
    }
    pub fn look(self, _l: NoteLook) -> Self {
        self
    }
    pub fn file(self, _p: impl Into<std::path::PathBuf>) -> Self {
        self
    }
}

#[derive(Debug, Clone)]
pub enum NoteEvent {
    Action { id: NoteId, key: String, reply: Option<String> },
    Closed { id: NoteId },
}

#[derive(Default)]
struct Submissions {
    pending: usize,
    failed: bool,
}

#[derive(Default)]
struct Batch {
    state: Mutex<Submissions>,
    ready: Condvar,
}

// Authorization and submission finish separately. If the system drops
// either callback, the sender still needs an answer.
struct Receipt(Mutex<Option<Arc<Batch>>>);

impl Receipt {
    fn finish(&self, accepted: bool) {
        let Some(batch) = self.0.lock().unwrap().take() else { return };
        let mut state = batch.state.lock().unwrap();
        state.failed |= !accepted;
        state.pending -= 1;
        if state.pending == 0 {
            batch.ready.notify_one();
        }
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        self.finish(false);
    }
}

type Submit = Arc<dyn Fn(Note, Arc<Receipt>) + Send + Sync>;

#[derive(Clone)]
pub struct Notifier {
    next: Arc<AtomicU64>,
    batch: Arc<Mutex<Arc<Batch>>>,
    submit: Option<Submit>,
}

impl Notifier {
    pub fn play_cue(&self, _name: &str, _volume: f32) {}
    pub fn badge(&self, _count: u32) {}
    pub fn new(_proxy: Proxy, app: impl Into<String>, entry: impl Into<String>) -> Self {
        Self::with_events(app, entry, |_| {})
    }
    pub fn with_events(_app: impl Into<String>, _entry: impl Into<String>, _on_event: impl Fn(NoteEvent) + Send + Sync + 'static) -> Self {
        let notes = Self::unconnected();
        #[cfg(target_os = "macos")]
        let notes = Self { submit: Some(Arc::new(macos::show)), ..notes };
        notes
    }
    /// One whose notes go nowhere, for a test: none reaches the screen.
    pub fn unconnected() -> Self {
        Self { next: Arc::new(AtomicU64::new(1)), batch: Arc::default(), submit: None }
    }
    /// An id no note has had, for a note shown later with it.
    pub fn new_id(&self) -> NoteId {
        NoteId(self.next.fetch_add(1, Ordering::Relaxed))
    }
    pub fn show_after_capture(&self, _note: Note) -> NoteId {
        self.new_id()
    }

    pub fn show(&self, id: Option<NoteId>, note: Note) -> NoteId {
        let nid = id.unwrap_or_else(|| self.new_id());
        if let Some(submit) = &self.submit {
            let batch = self.batch.lock().unwrap();
            batch.state.lock().unwrap().pending += 1;
            let receipt = Arc::new(Receipt(Mutex::new(Some(batch.clone()))));
            drop(batch);
            submit(note, receipt);
        }
        nid
    }

    /// Wait for the notification center to accept every note since the last sync.
    pub fn sync(&self, within: Duration) -> bool {
        if self.submit.is_none() {
            return false;
        }
        let batch = std::mem::take(&mut *self.batch.lock().unwrap());
        let state = batch.state.lock().unwrap();
        let (state, _) = batch.ready.wait_timeout_while(state, within, |s| s.pending != 0).unwrap();
        state.pending == 0 && !state.failed
    }

    pub fn close(&self, _id: NoteId) {}
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Arc, Note, Receipt};
    use block2::RcBlock;
    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2::{rc::autoreleasepool, runtime::Bool};
    use objc2_foundation::{NSBundle, NSError, NSString, NSUUID};
    use objc2_user_notifications::{UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNUserNotificationCenter};
    use std::sync::LazyLock;

    pub(super) fn show(note: Note, receipt: Arc<Receipt>) {
        static QUEUE: LazyLock<DispatchRetained<DispatchQueue>> = LazyLock::new(|| DispatchQueue::new("olo.notifications", None));
        QUEUE.exec_async(move || {
            autoreleasepool(|_| {
                // Asking for the notification center outside an app bundle can raise an exception.
                if NSBundle::mainBundle().bundleIdentifier().is_none_or(|id| id.is_empty()) {
                    return;
                }
                let authorized = on_authorization(note, move |request| {
                    let receipt = receipt.clone();
                    let sent = RcBlock::new(move |error: *mut NSError| receipt.finish(error.is_null()));
                    UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(request, Some(&sent));
                });
                UNUserNotificationCenter::currentNotificationCenter().requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert, &authorized);
            })
        });
    }

    fn on_authorization(note: Note, post: impl Fn(&UNNotificationRequest) + Send + Sync + 'static) -> RcBlock<dyn Fn(Bool, *mut NSError)> {
        RcBlock::new(move |granted: Bool, error: *mut NSError| {
            if !granted.as_bool() || !error.is_null() {
                return;
            }
            autoreleasepool(|_| {
                let content = UNMutableNotificationContent::new();
                content.setTitle(&NSString::from_str(&note.title));
                content.setBody(&NSString::from_str(&note.body));
                post(&UNNotificationRequest::requestWithIdentifier_content_trigger(&NSUUID::UUID().UUIDString(), &content, None));
            });
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_authorized_notifications_reach_macos_with_the_original_text() {
            let title = r#"Saved \"Draft""#;
            let body = "C:\\notes\\new\n\"Résumé\"";
            let (tx, rx) = std::sync::mpsc::channel();
            let callback = on_authorization(Note::new(title).body(body), move |request| {
                let content = request.content();
                tx.send((content.title().to_string(), content.body().to_string())).unwrap();
            });
            callback.call((Bool::NO, std::ptr::null_mut()));
            assert!(rx.try_recv().is_err());
            callback.call((Bool::YES, std::ptr::null_mut()));
            assert_eq!(rx.try_recv().unwrap(), (title.to_owned(), body.to_owned()));
        }
    }
}

#[cfg(test)]
#[test]
fn sync_reports_native_replies_and_keeps_late_answers_out_of_the_next_batch() {
    let (tx, rx) = std::sync::mpsc::channel();
    let notes = Notifier { submit: Some(Arc::new(move |note, reply| tx.send((note, reply)).unwrap())), ..Notifier::unconnected() };
    let post = || {
        notes.show(None, Note::new("Updates").shows(["--show", "updates"]).runs("open", ["updates"]));
        rx.try_recv().unwrap().1
    };
    let first = post();
    post().finish(true);
    first.finish(false);
    assert!(!notes.sync(Duration::ZERO));
    let late = post();
    assert!(!notes.sync(Duration::ZERO));
    post().finish(true);
    late.finish(false);
    assert!(notes.sync(Duration::ZERO));
    drop(post());
    assert!(!notes.sync(Duration::ZERO));
    assert!(!Notifier::unconnected().sync(Duration::ZERO));
}

pub fn put_away(_desktop_entry: &str, _within: Duration) -> bool {
    false
}

pub struct CaptureHold;
pub fn begin_capture(_desktop_entry: &str, _within: Duration) -> Option<CaptureHold> {
    None
}

pub fn before_sharing() -> Result<(), String> {
    Ok(())
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

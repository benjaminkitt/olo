//! Cross-platform desktop notifications for non-Linux targets (macOS ARM64).

use std::sync::atomic::{AtomicU64, Ordering};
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
    pub fn runs(self, _key: impl Into<String>, _args: Vec<String>) -> Self {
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

#[derive(Clone)]
pub struct Notifier {
    next: std::sync::Arc<AtomicU64>,
    /// Whether a note is shown at all (none from `unconnected`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    shows: bool,
}

impl Notifier {
    pub fn play_cue(&self, _name: &str, _volume: f32) {}
    pub fn badge(&self, _count: u32) {}
    pub fn new(_proxy: Proxy, _app: impl Into<String>, _entry: impl Into<String>) -> Self {
        Self { next: std::sync::Arc::new(AtomicU64::new(1)), shows: true }
    }
    pub fn with_events(_app: impl Into<String>, _entry: impl Into<String>, _on_event: impl Fn(NoteEvent) + Send + Sync + 'static) -> Self {
        Self { next: std::sync::Arc::new(AtomicU64::new(1)), shows: true }
    }
    /// One whose notes go nowhere, for a test: none reaches the screen.
    pub fn unconnected() -> Self {
        Self { next: std::sync::Arc::new(AtomicU64::new(1)), shows: false }
    }
    /// An id no note has had, for a note shown later with it.
    pub fn new_id(&self) -> NoteId {
        NoteId(self.next.fetch_add(1, Ordering::Relaxed))
    }
    pub fn show(&self, id: Option<NoteId>, note: Note) -> NoteId {
        let nid = id.unwrap_or_else(|| self.new_id());
        #[cfg(target_os = "macos")]
        if self.shows {
            macos::show(note);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = note;
        nid
    }
    pub fn close(&self, _id: NoteId) {}
}

#[cfg(target_os = "macos")]
mod macos {
    use super::Note;
    use block2::RcBlock;
    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2::{rc::autoreleasepool, runtime::Bool};
    use objc2_foundation::{NSBundle, NSError, NSString, NSUUID};
    use objc2_user_notifications::{UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNUserNotificationCenter};
    use std::sync::LazyLock;

    pub(super) fn show(note: Note) {
        static QUEUE: LazyLock<DispatchRetained<DispatchQueue>> = LazyLock::new(|| DispatchQueue::new("olo.notifications", None));
        QUEUE.exec_async(move || {
            autoreleasepool(|_| {
                // Asking for the notification center outside an app bundle can raise an exception.
                if NSBundle::mainBundle().bundleIdentifier().is_none_or(|id| id.is_empty()) {
                    return;
                }
                let authorized = on_authorization(note, |request| {
                    UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(request, None);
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

pub fn put_away(_desktop_entry: &str, _within: Duration) -> bool {
    false
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

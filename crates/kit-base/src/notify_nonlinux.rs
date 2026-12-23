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
            let title = note.title.replace('"', "\\\"");
            let body = note.body.replace('"', "\\\"");
            let script = format!("display notification \"{body}\" with title \"{title}\"");
            let _ = std::process::Command::new("osascript").args(["-e", &script]).spawn();
        }
        let _ = note;
        nid
    }
    pub fn close(&self, _id: NoteId) {}
}

pub fn put_away(_desktop_entry: &str, _within: Duration) -> bool {
    false
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

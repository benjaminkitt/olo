//! Capture requests at the kit boundary. Headless workspaces use the
//! disconnected notifier so no bus, sound service or speaker is needed.
use super::*;
use std::sync::Mutex;

#[derive(Debug, PartialEq)]
pub(crate) enum Sent {
    Show(NoteId, Box<Note>),
    Close(NoteId),
    Cue(String, f32),
    Badge(u32),
}

pub(super) struct Recorder {
    sink: Notifier,
    sent: Mutex<Vec<Sent>>,
}

impl Recorder {
    pub(super) fn new(sink: Notifier) -> Self {
        Self { sink, sent: Mutex::default() }
    }

    pub(super) fn show(&self, previous: Option<NoteId>, note: Note) -> NoteId {
        let id = self.sink.show(previous, note.clone());
        self.sent.lock().unwrap().push(Sent::Show(id, Box::new(note)));
        id
    }

    pub(super) fn close(&self, id: NoteId) {
        self.sink.close(id);
        self.sent.lock().unwrap().push(Sent::Close(id));
    }

    pub(super) fn play_cue(&self, name: &str, volume: f32) {
        self.sink.play_cue(name, volume);
        self.sent.lock().unwrap().push(Sent::Cue(name.into(), volume));
    }

    pub(super) fn badge(&self, count: u32) {
        self.sink.badge(count);
        self.sent.lock().unwrap().push(Sent::Badge(count));
    }
}

impl Attention {
    pub(crate) fn offline() -> Self {
        Self::with_notifier(Notifier::unconnected())
    }

    pub(crate) fn take_sent(&self) -> Vec<Sent> {
        std::mem::take(&mut *self.notifier.sent.lock().unwrap())
    }
}

//! Native controls around an isolated preview supplied by a terminal program.
//! The program can change the preview. Only the owner can answer or save it.

#[cfg(test)]
mod tests;

use crate::{Desktop, EmbeddedPreview};
use olo_kit::{
    ClickEvent, Cx, Element, IntoElement as _, ParentElement as _, Styled as _, View, WindowCx, WindowHandle, WindowOptions, agent, div, metrics as m, px, style, theme,
    widgets::{Button, StringView},
};
use serde_json::{Map, Value};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::sync::oneshot;

/// Maximum encoded size of a reply to the terminal program, in bytes.
pub const MAX_REPLY_BYTES: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Panel,
    Form,
    Approval,
}

/// The broker assigns increasing revisions to the same program's pages.
pub struct Page {
    pub revision: u64,
    pub desktop: Desktop,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Presented(u64),
    Failed(u64, String),
    Send(u64, Value),
    Approve(u64, Value),
    Decline(u64),
    Dismissed,
}

type Notify = Arc<dyn Fn(Event) + Send + Sync>;
type Save = Box<dyn Fn(u64, Value, &mut WindowCx) + Send + Sync>;

struct Life {
    requested: AtomicU64,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct Handle {
    window: WindowHandle<Panel>,
    life: Arc<Life>,
}

impl Handle {
    /// Returns whether a newer page was queued. Presented confirms its first frame.
    pub fn update(&self, page: Page) -> bool {
        if self.life.closed.load(Ordering::Acquire) || self.life.requested.fetch_max(page.revision, Ordering::AcqRel) >= page.revision {
            return false;
        }
        self.window.messenger().send(Message::Update(Box::new(page)))
    }

    /// Capture the displayed state for the next replacement. This never
    /// sends an answer to the program. Retry if an edit is still pending.
    pub fn snapshot(&self) -> impl Future<Output = Option<Value>> + Send + 'static {
        let handle = self.clone();
        let revision = self.life.requested.load(Ordering::Acquire);
        async move {
            let (tx, rx) = oneshot::channel();
            if handle.life.closed.load(Ordering::Acquire) || !handle.window.messenger().send(Message::Snapshot(revision, tx)) {
                return None;
            }
            let state = rx.await.ok()?;
            (!handle.life.closed.load(Ordering::Acquire) && handle.life.requested.load(Ordering::Acquire) == revision).then_some(state)
        }
    }

    pub fn notice(&self, text: String) -> bool {
        !self.life.closed.load(Ordering::Acquire) && self.window.messenger().send(Message::Notice(text))
    }

    /// Close after the program exits. Only a user close emits Dismissed.
    pub fn close(&self) -> bool {
        !self.life.closed.swap(true, Ordering::AcqRel) && self.window.messenger().send(Message::Close)
    }
}

/// Open on a running Olo desktop. The broker supplies the session and
/// host label independently of the program. Both callbacks run on the
/// window looper. Queue any I/O on a worker. Save can open a local
/// file panel with olo_kit::file_panel::show_here.
pub fn open(source: &str, mode: Mode, page: Page, notify: impl Fn(Event) + Send + Sync + 'static, save: impl Fn(u64, Value, &mut WindowCx) + Send + Sync + 'static) -> Handle {
    let source = single_line(source);
    let life = Arc::new(Life { requested: AtomicU64::new(page.revision), closed: AtomicBool::new(false) });
    let owner = life.clone();
    let window = olo_kit::open_window(WindowOptions::new("Program panel", 620., 440.).floating().min_size(420., 260.), move |cx| {
        agent::protect(cx, mode == Mode::Approval);
        let mut panel = Panel {
            mode,
            source,
            life: owner,
            notify: Arc::new(notify),
            save: Box::new(save),
            revision: page.revision,
            opening: None,
            visible: None,
            notice: String::new(),
            captured_input: None,
            collecting: false,
            answered: false,
        };
        panel.load(page, cx);
        panel
    });
    Handle { window, life }
}

fn single_line(s: &str) -> String {
    s.chars()
        .take(256)
        .map(|c| match c {
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

struct Frame {
    revision: u64,
    pane: EmbeddedPreview,
    shown: bool,
}

struct Panel {
    mode: Mode,
    source: String,
    life: Arc<Life>,
    notify: Notify,
    save: Save,
    revision: u64,
    opening: Option<Frame>,
    visible: Option<Frame>,
    notice: String,
    captured_input: Option<u64>,
    collecting: bool,
    answered: bool,
}

enum Message {
    Update(Box<Page>),
    Present(u64),
    Displayed(u64),
    Snapshot(u64, oneshot::Sender<Value>),
    Captured(u64, u64, Value, oneshot::Sender<Value>),
    Collected(u64, u64, u64, Action, Result<Value, CollectError>),
    Notice(String),
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Save,
    Send,
    Approve,
    Decline,
}

// Keep only the ownership information needed to reopen a saved copy.
// A reply to the program contains only its current state fields.
fn answer(state: &Value, save: bool) -> Option<Value> {
    let mut copy = Map::new();
    for (name, value) in state.as_object()? {
        if !name.starts_with('$') {
            copy.insert(name.clone(), value.clone());
        }
    }
    if save {
        let meta = state.get("$otalk")?;
        let mut safe = Map::new();
        for key in ["app", "version", "slots"] {
            safe.insert(key.to_owned(), meta.get(key)?.clone());
        }
        copy.insert("$otalk".to_owned(), Value::Object(safe));
    }
    Some(Value::Object(copy))
}

#[derive(Debug, PartialEq, Eq)]
enum CollectError {
    Unavailable,
    TooLarge,
}

// Count escaped strings and JSON punctuation on the worker. Stop at
// the first excess byte without keeping a second copy of a large reply.
struct Budget(usize);

impl std::io::Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn collect(state: &Value, save: bool) -> Result<Value, CollectError> {
    let data = answer(state, save).ok_or(CollectError::Unavailable)?;
    if !save {
        serde_json::to_writer(Budget(MAX_REPLY_BYTES), &data).map_err(|_| CollectError::TooLarge)?;
    }
    Ok(data)
}

impl Panel {
    fn requested(&self, revision: u64) -> bool {
        self.life.requested.load(Ordering::Acquire) == revision && !self.life.closed.load(Ordering::Acquire)
    }

    fn load(&mut self, page: Page, cx: &mut Cx<Self>) {
        let Page { revision, desktop } = page;
        if !self.requested(revision) {
            return;
        }
        if self.captured_input.is_none() {
            self.captured_input = self.input(cx);
        }
        self.revision = revision;
        self.collecting = false;
        self.notice.clear();
        let pane = desktop.embed(
            move |w: &mut Self, result, cx| {
                if let Err(error) = result
                    && w.visible.as_ref().is_some_and(|v| v.revision == revision)
                    && w.requested(revision)
                {
                    w.failed(revision, error);
                }
                cx.invalidate();
            },
            cx,
        );
        pane.0.update(cx, |preview, _| preview.watch_sample_problems());
        self.opening = Some(Frame { revision, pane, shown: false });
        cx.invalidate();
    }

    fn failed(&mut self, revision: u64, error: &str) {
        self.notice = single_line(error);
        (self.notify)(Event::Failed(revision, self.notice.clone()));
    }

    fn present(&mut self, revision: u64, cx: &mut Cx<Self>) {
        if !self.requested(revision) {
            return;
        }
        let Some(next) = self.opening.as_ref().filter(|f| f.revision == revision) else { return };
        let Some(result) = next.pane.present(cx) else { return };
        let frame = self.opening.take();
        let captured = self.captured_input.take();
        match result {
            Ok(()) if self.visible.is_some() && (captured.is_none() || self.input(cx) != captured) => {
                self.failed(revision, olo_kit::words::tr("Wait for the last change to finish, then try again."));
            }
            Ok(()) => {
                self.visible = frame;
                self.notice.clear();
            }
            Err(error) => self.failed(revision, &error),
        }
        cx.invalidate();
    }

    fn ready(&self, cx: &Cx<Self>) -> Option<u64> {
        let current = self.visible.as_ref()?;
        (current.shown && !self.collecting && !self.answered && self.opening.is_none() && self.requested(self.revision) && current.pane.ready(cx)).then_some(current.revision)
    }

    fn ready_for(&self, action: Action, cx: &Cx<Self>) -> Option<u64> {
        let revision = self.ready(cx)?;
        if matches!(action, Action::Send | Action::Approve) && !self.visible.as_ref()?.pane.0.read(cx).sample_valid() {
            return None;
        }
        Some(revision)
    }

    fn input(&self, cx: &Cx<Self>) -> Option<u64> {
        self.visible.as_ref()?.pane.0.read(cx).sample_input(cx)
    }

    fn sample(&self, cx: &Cx<Self>) -> Option<(u64, Arc<Value>)> {
        let child = self.visible.as_ref()?.pane.0.read(cx);
        Some((child.sample_input(cx)?, child.sample_state()?))
    }

    fn act(&mut self, action: Action, revision: u64, cx: &mut Cx<Self>) {
        if !cx.is_window_active() || agent::invoking() || self.ready_for(action, cx) != Some(revision) {
            return;
        }
        if action == Action::Decline {
            self.notice.clear();
            self.answered = true;
            (self.notify)(Event::Decline(revision));
        } else if let Some((input, state)) = self.sample(cx) {
            self.collecting = true;
            let request = self.revision;
            let to = cx.messenger();
            olo_kit::app_kit::pool::run(move || {
                to.send(Message::Collected(request, revision, input, action, collect(&state, action == Action::Save)));
            })
            .detach();
        } else {
            self.notice = olo_kit::words::tr("Wait for the last change to finish, then try again.").to_owned();
        }
        cx.invalidate();
    }

    fn collected(&mut self, revision: u64, input: u64, action: Action, state: Result<Value, CollectError>, cx: &mut Cx<Self>) {
        if !self.collecting || self.visible.as_ref().is_none_or(|f| f.revision != revision) {
            return;
        }
        self.collecting = false;
        cx.invalidate();
        if !cx.is_window_active() || self.ready_for(action, cx) != Some(revision) {
            return;
        }
        if self.input(cx) != Some(input) {
            self.notice = olo_kit::words::tr("Wait for the last change to finish, then try again.").to_owned();
            return;
        }
        let state = match state {
            Ok(state) => state,
            Err(CollectError::TooLarge) => {
                self.notice = olo_kit::words::tr("This reply is too large. Shorten it and try again.").to_owned();
                return;
            }
            Err(CollectError::Unavailable) => {
                self.failed(revision, olo_kit::words::tr("The program panel has no state to share."));
                return;
            }
        };
        self.notice.clear();
        match action {
            Action::Save => (self.save)(revision, state, cx),
            Action::Send => (self.notify)(Event::Send(revision, state)),
            Action::Approve => {
                self.answered = true;
                (self.notify)(Event::Approve(revision, state));
            }
            Action::Decline => {}
        }
    }

    fn surface(&self, cx: &mut Cx<Self>) -> Element {
        let send_after_layout = |message, cx: &mut Cx<Self>| {
            let to = cx.messenger();
            cx.after_flush(move |_| {
                to.send(message);
            });
        };
        if let Some(next) = &self.opening {
            if next.pane.ready(cx) {
                send_after_layout(Message::Present(next.revision), cx);
            }
            next.pane.preparing(self.visible.as_ref().map(|v| &v.pane))
        } else if let Some(current) = &self.visible {
            if !current.shown && current.pane.ready(cx) {
                send_after_layout(Message::Displayed(current.revision), cx);
            }
            current.pane.body()
        } else {
            div().flex_1().into_element()
        }
    }
}

impl View for Panel {
    type Message = Message;

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let row = || div().flex().flex_row().items_center().gap(px(m::SPACING)).flex_shrink_0();
        let mut header = row().child(StringView::new("Program panel").bold(true)).child(div().flex_1().min_w_0().child(StringView::new(self.source.clone()).name(true)));
        if self.opening.is_some() {
            header = header.child(StringView::new("Opening preview…"));
        }
        let button = |label: &'static str, action| {
            let ready = self.ready_for(action, cx);
            Button::new(label).enabled(ready.is_some()).on_click(cx.listener(move |w: &mut Self, e: &ClickEvent, cx| {
                if let Some(revision) = ready
                    && e.standard_click()
                {
                    w.act(action, revision, cx);
                }
            }))
        };
        let close = Button::new("Close").on_click(cx.listener(|_: &mut Self, e: &ClickEvent, cx| {
            if e.standard_click() && !agent::invoking() {
                cx.close_window();
            }
        }));
        let footer = row().flex_wrap().child(button("Save a Copy…", Action::Save)).child(div().flex_1()).child(close);
        let footer = match self.mode {
            Mode::Approval => footer.child(button("Decline", Action::Decline)).child(button("Approve", Action::Approve)),
            Mode::Panel | Mode::Form => footer.child(button("Send", Action::Send)),
        };
        let mut body = div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SPACING))
            .child(header)
            .child(StringView::new("Only this program receives your answer.").wrap(true))
            .child(self.surface(cx));
        if !self.notice.is_empty() {
            body = body.child(StringView::new(self.notice.clone()).cut_words(true).color(style::c(theme::palette().failure)));
        }
        body.child(footer).into_element()
    }

    fn message(&mut self, message: Message, cx: &mut Cx<Self>) {
        if self.life.closed.load(Ordering::Acquire) {
            cx.close_window();
            return;
        }
        match message {
            Message::Update(page) => self.load(*page, cx),
            Message::Present(revision) => self.present(revision, cx),
            Message::Displayed(revision) => {
                if self.requested(revision)
                    && let Some(current) = self.visible.as_mut().filter(|v| v.revision == revision && !v.shown && v.pane.ready(cx))
                {
                    current.shown = true;
                    cx.invalidate();
                    (self.notify)(Event::Presented(revision));
                }
            }
            Message::Snapshot(request, reply) => {
                if self.requested(request)
                    && self.ready(cx).is_some()
                    && !reply.is_closed()
                    && let Some((input, state)) = self.sample(cx)
                {
                    let to = cx.messenger();
                    olo_kit::app_kit::pool::run(move || {
                        if let Some(copy) = answer(&state, true) {
                            to.send(Message::Captured(request, input, copy, reply));
                        }
                    })
                    .detach();
                }
            }
            Message::Captured(request, input, state, reply) => {
                if self.requested(request) && self.ready(cx).is_some() && self.input(cx) == Some(input) && reply.send(state).is_ok() {
                    self.captured_input = Some(input);
                }
            }
            Message::Collected(request, revision, input, action, state) => {
                if self.revision == request {
                    self.collected(revision, input, action, state, cx);
                }
            }
            Message::Notice(text) => {
                self.notice = single_line(&text);
                cx.invalidate();
            }
            Message::Close => cx.close_window(),
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        if !self.life.closed.swap(true, Ordering::AcqRel) {
            (self.notify)(Event::Dismissed);
        }
    }
}

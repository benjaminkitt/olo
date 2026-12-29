//! What the portal's dialogs share: a window over the app that asked (its
//! exported handle, xdg-foreign), and an answer given once. A dialog that
//! goes without answering (closed from its tab, cancelled by the app,
//! the portal ending) answers no as its view is dropped, so a request never
//! waits on a window that isn't there.

use std::time::{Duration, Instant};

use olo_kit::{Cx, View, WindowHandle, WindowOptions};

/// Give the person half a second to see the request before a click
/// or key can share a screen or grant control. Start when the dialog
/// first has the keyboard. The picker also checks this on a double click.
pub fn can_grant<V: View>(cx: &mut Cx<V>) -> bool {
    const DELAY: Duration = Duration::from_millis(500);
    #[derive(Default)]
    struct Activated(Option<Instant>);

    if let Some(at) = cx.window_state::<Activated>().0 {
        return at.elapsed() >= DELAY;
    }
    if cx.is_window_active() {
        cx.window_state::<Activated>().0 = Some(Instant::now());
        cx.after_do(DELAY, |_, cx| cx.invalidate());
    }
    false
}

/// An answer to a request, given once: `give`n, or `cancel` when dropped
/// unanswered.
pub struct Answer<T> {
    reply: async_channel::Sender<T>,
    cancel: Option<T>,
}

impl<T> Answer<T> {
    pub fn new(reply: async_channel::Sender<T>, cancel: T) -> Answer<T> {
        Answer { reply, cancel: Some(cancel) }
    }

    /// Answers with `value` (only the first answer counts).
    pub fn give(&mut self, value: T) {
        if self.cancel.take().is_some() {
            let _ = self.reply.try_send(value);
        }
    }
}

impl<T> Drop for Answer<T> {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = self.reply.try_send(cancel);
        }
    }
}

/// `options` over `parent` (as a portal names it: `wayland:HANDLE`, or "").
pub fn over(options: WindowOptions, parent: &str) -> WindowOptions {
    if parent.is_empty() { options } else { options.foreign_parent(parent) }
}

/// A dialog on screen, as the portal keeps it: to close when the app
/// that asked cancels, and to know it's still up (an upgrade waits).
pub enum Shown {
    Here { close: Box<dyn Fn() + Send>, open: Box<dyn Fn() -> bool + Send> },
    AfterReload(crate::dialog::Open),
}

impl Shown {
    pub fn of<V: View>(window: WindowHandle<V>) -> Shown {
        let closing = window.clone();
        Self::Here { close: Box::new(move || closing.close()), open: Box::new(move || window.is_open()) }
    }

    /// Closes it (it answers no as it goes).
    pub fn close(&self) {
        match self {
            Self::Here { close, .. } => close(),
            Self::AfterReload(dialog) => dialog.close(),
        }
    }

    pub fn is_open(&self) -> bool {
        match self {
            Self::Here { open, .. } => open(),
            Self::AfterReload(dialog) => dialog.is_open(),
        }
    }
}

/// Opens a dialog showing the view `build` makes, with the keyboard. A
/// close from its tab drops it (answering no).
pub fn open<V: View>(options: WindowOptions, build: impl FnOnce(&mut olo_kit::Cx<V>) -> V + Send + 'static) -> WindowHandle<V> {
    olo_kit::open_window(options, move |cx| {
        cx.activate_window();
        build(cx)
    })
}

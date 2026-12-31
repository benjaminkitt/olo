//! Only the trusted host can ask for an access review. A script can't
//! provide the reason, choose the operation or see the decision.

use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, OnceLock, Weak, mpsc},
    time::Duration,
};

use anyhow::{Context as _, Result};
use olo_kit::{
    Cx, Element, ParentElement as _, Styled as _, div, metrics as m, px,
    widgets::{Button, Tone, alert_card},
};

use crate::bridge::{Message, Window};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccessRequest {
    pub operation: String,
    pub reason: String,
}

type Check = Box<dyn Fn() -> Result<Option<AccessRequest>> + Send + Sync>;
type Review = Box<dyn Fn(&AccessRequest, ReviewWindow) -> Result<()> + Send + Sync>;

/// A one-use export of the window where the person requested the
/// review. Only that window keeps the broker connection alive.
pub struct ReviewWindow {
    handle: mpsc::Receiver<Option<String>>,
    owner: Weak<Pending>,
}

#[derive(Default)]
pub(crate) struct Pending(OnceLock<UnixStream>);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(socket) = self.0.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

impl ReviewWindow {
    pub(crate) fn export(cx: &olo_kit::WindowCx, slot: &mut Option<Arc<Pending>>) -> Self {
        let owner = Arc::downgrade(slot.insert(Arc::default()));
        let (send, handle) = mpsc::channel();
        cx.export_handle(move |handle| {
            let _ = send.send(handle);
        });
        Self { handle, owner }
    }

    /// On the host worker, attach the helper's lifetime to the panel.
    /// A window closed before its export arrives cannot start a review.
    pub fn connect(self, broker: &std::path::Path) -> Result<(UnixStream, String)> {
        let handle = self.handle.recv_timeout(Duration::from_secs(5)).ok().flatten().context("The review window is unavailable.")?;
        let owner = self.owner.upgrade().context("The review window closed.")?;
        let socket = UnixStream::connect(broker)?;
        owner.0.set(socket.try_clone()?).map_err(|_| anyhow::anyhow!("A review is already open."))?;
        Ok((socket, handle))
    }
}

pub(crate) struct Hooks {
    pub(crate) check: Check,
    pub(crate) review: Option<Review>,
}

impl Hooks {
    fn run(&self, expected: Option<(AccessRequest, ReviewWindow)>) -> Result<Option<AccessRequest>> {
        let current = (self.check)()?;
        if let Some((request, window)) = expected
            && current.as_ref() == Some(&request)
            && let Some(review) = &self.review
        {
            review(&request, window)?;
            (self.check)()
        } else {
            Ok(current)
        }
    }
}

pub(crate) struct Denied {
    pub(crate) revision: String,
    reason: Result<AccessRequest, String>,
}

impl Denied {
    /// An unavailable service cannot confirm that access was revoked.
    pub(crate) fn confirmed(&self) -> bool {
        self.reason.is_ok()
    }

    pub(crate) fn disconnected(revision: &str) -> Self {
        Self { revision: revision.to_owned(), reason: Err("The data service disconnected. Choose Retry to reconnect.".into()) }
    }

    pub(crate) fn check(hooks: Option<&Hooks>, revision: &str) -> Option<Self> {
        let hooks = hooks?;
        let reason = match (hooks.check)() {
            Ok(None) => return None,
            Ok(Some(request)) => Ok(request),
            Err(error) => Err(error.to_string()),
        };
        Some(Self { revision: revision.to_owned(), reason })
    }
}

#[derive(Default)]
pub(crate) struct Panel {
    reviewing: Option<Arc<Pending>>,
    request: Option<AccessRequest>,
    failure: Option<String>,
    busy: bool,
    pending: bool,
    pub(crate) revision: Option<String>,
    epoch: u64,
}

impl Panel {
    pub(crate) fn waiting(&self, epoch: u64) -> bool {
        self.epoch == epoch && self.busy
    }

    #[cfg(test)]
    pub(crate) fn needs_review(&self) -> bool {
        self.request.is_some() && !self.busy
    }

    pub(crate) fn deny(&mut self, denied: Denied) {
        self.clear();
        self.revision = Some(denied.revision);
        match denied.reason {
            Ok(request) => self.request = Some(request),
            Err(error) => self.failure = Some(error),
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = Self { epoch: self.epoch + 1, ..Self::default() };
    }

    pub(crate) fn check(&mut self, hooks: Option<&Arc<Hooks>>, review: bool, cx: &mut Cx<Window>) {
        if !self.shown() {
            return;
        }
        let Some(hooks) = hooks.cloned() else { return };
        if self.busy {
            self.pending = true;
            return;
        }
        let wanted = self.request.clone().filter(|_| review).map(|request| (request, ReviewWindow::export(cx, &mut self.reviewing)));
        self.busy = true;
        cx.invalidate();
        let epoch = self.epoch;
        cx.work(move || hooks.run(wanted).map_err(|error| error.to_string()), move |reply| Message::Access(epoch, reply));
    }

    pub(crate) fn completed(&mut self, epoch: u64, response: Result<Option<AccessRequest>, String>, hooks: Option<&Arc<Hooks>>, cx: &mut Cx<Window>) -> bool {
        if self.epoch != epoch {
            return false;
        }
        let previous = self.shown();
        self.reviewing = None;
        self.busy = false;
        match response {
            Ok(request) => {
                self.request = request;
                self.failure = None;
            }
            Err(error) => self.failure = Some(error),
        }
        if previous || self.shown() {
            cx.invalidate();
        }
        if std::mem::take(&mut self.pending) {
            self.check(hooks, false, cx);
        }
        previous && !self.shown()
    }

    pub(crate) fn shown(&self) -> bool {
        self.request.is_some() || self.failure.is_some()
    }

    pub(crate) fn card(&self, review: bool, cx: &mut Cx<Window>) -> Option<Element> {
        let (tone, title, reason) =
            if let Some(error) = &self.failure { (Tone::Failure, "Couldn’t check access", error) } else { (Tone::Warning, "Access required", &self.request.as_ref()?.reason) };
        let mut buttons = div().flex().justify_end().gap(px(m::TIGHT)).child(Button::new("Retry").enabled(!self.busy).on_click(cx.listener(|w: &mut Window, _, cx| w.check_access(false, cx))));
        if review && self.request.is_some() {
            buttons = buttons.child(Button::new("Review Access…").enabled(!self.busy).on_click(cx.listener(|w: &mut Window, _, cx| w.check_access(true, cx))));
        }
        Some(div().p(px(m::SPACING)).flex_shrink_0().child(alert_card(tone, title, reason.clone(), buttons)))
    }
}

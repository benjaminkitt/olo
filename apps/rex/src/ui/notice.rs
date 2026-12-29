//! A floating notice can pause while the pointer is over it. Its
//! deadline shares the workspace timer with keyboard hints.

use super::*;

#[derive(Default)]
pub(super) struct WindowNotice {
    message: olo_kit::due::Notice,
    remaining: Option<Duration>,
    pub(super) serial: u64,
}

impl WindowNotice {
    pub(super) fn say(&mut self, text: impl Into<olo_kit::SharedString>, duration: Duration) {
        self.serial = self.serial.wrapping_add(1);
        self.remaining = None;
        self.message.say(text, duration);
    }

    pub(super) fn text(&self) -> Option<&olo_kit::SharedString> {
        self.message.text()
    }

    pub(super) fn until(&self) -> Option<Instant> {
        self.message.until()
    }

    pub(super) fn clear(&mut self) {
        self.remaining = None;
        self.message.clear();
    }

    pub(super) fn hover(&mut self, serial: u64, inside: bool) -> bool {
        // A notice can be replaced under a stationary pointer. The old
        // exit must leave the replacement's deadline alone.
        if serial != self.serial {
            return false;
        }
        let Some(text) = self.text().cloned() else { return false };
        if inside {
            let Some(remaining) = self.until().and_then(|end| end.checked_duration_since(Instant::now())) else { return false };
            if remaining.is_zero() {
                return false;
            }
            self.remaining = Some(remaining);
            self.message.keep(text);
        } else {
            let Some(remaining) = self.remaining.take() else { return false };
            self.message.say(text, remaining);
        }
        true
    }
}

impl RexWindow {
    pub(super) fn floating_notice(&self) -> Option<&olo_kit::SharedString> {
        if self.problem.is_some() || self.overlay.is_some() || self.role != WinRole::Workspace || crate::alternate::profile().is_none() {
            return None;
        }
        self.notice.text()
    }

    pub(super) fn dismiss_notice(&mut self, cx: &mut olo_kit::Cx<Self>) -> bool {
        if self.floating_notice().is_none() {
            return false;
        }
        self.notice.clear();
        cx.invalidate();
        true
    }
}

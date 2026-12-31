//! Give each clipboard read a place before asking the owner for data.
//! Replies can arrive in either order, even after another terminal opens.
use super::*;
use olo_armada_proto::PtyKey;
use std::collections::VecDeque;

pub(crate) const PASTE_QUEUE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    visit: u64,
    number: u64,
}

enum Part {
    Waiting(Ticket, Instant),
    /// The clipboard answered. The upload now has its own progress and Stop button.
    Uploading(Ticket),
    Paste(String, Instant),
    Key(Vec<u8>, Option<PtyKey>, Instant),
    /// A wheel turn's arrows, and whether Shift was held as it turned.
    Arrows(i32, bool),
}

impl Part {
    fn cost(&self) -> usize {
        match self {
            Self::Waiting(..) | Self::Uploading(_) => 1,
            Self::Paste(s, _) => s.len().max(1),
            Self::Key(bytes, ..) => bytes.len(),
            Self::Arrows(lines, _) => lines.unsigned_abs() as usize * 3,
        }
    }
}

/// A host switch can leave the previous host's terminal on screen
/// after the new one has started accepting input.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum HostScreen {
    #[default]
    Current,
    Waiting,
    Attached,
}

#[derive(Default)]
pub(super) struct Pastes {
    pub(super) host: Cell<HostScreen>,
    pub(super) visit: u64,
    next: u64,
    queue: VecDeque<Part>,
    bytes: usize,
}

impl Pastes {
    pub(super) fn leave(&mut self) {
        self.visit += 1;
        self.clear();
    }

    pub(super) fn clear(&mut self) {
        self.queue.clear();
        self.bytes = 0;
    }

    pub(super) fn waiting(&self) -> bool {
        !self.queue.is_empty()
    }

    fn push(&mut self, part: Part) -> bool {
        self.bytes += part.cost();
        self.queue.push_back(part);
        self.bytes <= PASTE_QUEUE_BYTES
    }
}

impl TerminalView {
    pub(crate) fn leaving_host(&mut self) {
        self.pastes.host.set(HostScreen::Waiting);
    }

    pub(crate) fn expire_paste(&mut self, cx: &mut Cx<Self>) {
        self.pastes.clear();
        if let Some(hold) = &mut self.held {
            hold.discard();
        }
        self.show_notice(olo_kit::tr!("Paste canceled.").into(), cx);
    }

    fn check_paste_time(&mut self, cx: &mut Cx<Self>) {
        if let Some(Part::Waiting(_, asked)) = self.pastes.queue.front()
            && self.redraw_now().saturating_duration_since(*asked) >= Duration::from_secs(2)
        {
            self.expire_paste(cx);
        }
    }

    /// The place of a paste asked for now. A job's terminal that nothing reads gives it none:
    /// kept till its next whole copy, the text went to a screen the person hadn't seen.
    pub(crate) fn reserve_paste(&mut self, cx: &mut Cx<Self>) -> Ticket {
        self.check_paste_time(cx);
        self.pastes.next += 1;
        let ticket = Ticket { visit: self.pastes.visit, number: self.pastes.next };
        // A clipboard reply may arrive after the new screen. Refuse the
        // ticket now, including any Return held behind the rejected paste.
        if self.pastes.host.get() != HostScreen::Current || (!self.unlocked_unread() && !self.pastes.push(Part::Waiting(ticket, self.redraw_now()))) {
            self.expire_paste(cx);
        }
        ticket
    }

    pub(crate) fn awaits_paste(&mut self, ticket: Ticket, cx: &mut Cx<Self>) -> bool {
        self.check_paste_time(cx);
        self.pastes.queue.iter().any(|part| matches!(part, Part::Waiting(id, _) if *id == ticket))
    }

    pub(crate) fn uploading(&mut self, ticket: Ticket) {
        if let Some(slot) = self.pastes.queue.iter_mut().find(|part| matches!(part, Part::Waiting(id, _) if *id == ticket)) {
            *slot = Part::Uploading(ticket);
        }
    }

    /// A Return behind an unsuccessful upload could run a line without the file.
    /// Keep earlier input and leave a different terminal's queue alone.
    pub(crate) fn cancel_upload(&mut self, ticket: Ticket) {
        if let Some(at) = self.pastes.queue.iter().position(|part| matches!(part, Part::Uploading(id) if *id == ticket)) {
            self.pastes.bytes -= self.pastes.queue.drain(at..).map(|p| p.cost()).sum::<usize>();
        }
    }

    /// Never queue paths behind another paste, or type them into a later visit.
    pub(crate) fn paste_paths(&mut self, ticket: Ticket, attached: bool, text: &str, complete: bool, cx: &mut Cx<Self>) -> bool {
        if !matches!(self.pastes.queue.front(), Some(Part::Uploading(id)) if *id == ticket) || self.held.is_some() {
            return false;
        }
        let to_bar = matches!(&self.lock, Lock::Locked(say) if say.redirect == Redirect::Bar);
        if !(to_bar || attached && self.may_send(Sent::Typed)) {
            return false;
        }
        self.pastes.queue.pop_front();
        self.pastes.bytes -= 1;
        if !complete {
            self.pastes.clear();
        }
        self.message(TermMsg::Paste(text.to_owned()), cx);
        self.send_ready(cx);
        true
    }

    pub(super) fn queue_key(&mut self, bytes: Vec<u8>, key: Option<PtyKey>, cx: &mut Cx<Self>) {
        self.check_paste_time(cx);
        // A Return that discovers the timeout still belongs to the discarded line.
        if self.pastes.waiting() && !self.pastes.push(Part::Key(bytes, key, self.redraw_now())) {
            self.expire_paste(cx);
        }
    }

    pub(super) fn wheel_arrows(&mut self, lines: i32, shift: bool, cx: &mut Cx<Self>) {
        if self.held.is_some() || !self.may_send(Sent::Typed) {
            return;
        }
        if self.pastes.waiting() {
            self.check_paste_time(cx);
            if self.pastes.waiting() {
                if !self.pastes.push(Part::Arrows(lines, shift)) {
                    self.expire_paste(cx);
                }
                return;
            }
        }
        self.write_arrows(lines, cx);
    }

    fn write_arrows(&mut self, lines: i32, cx: &mut Cx<Self>) {
        if self.held.is_none() && let Some(cb) = self.on_input.clone() {
            let app_cursor = self.drawn.borrow().term.dec_mode(1);
            cb(mouse::arrows(lines > 0, lines.unsigned_abs(), app_cursor), 0, cx);
        }
    }

    pub(crate) fn paste_answer(&mut self, ticket: Ticket, text: Option<String>, cx: &mut Cx<Self>) {
        self.check_paste_time(cx);
        let Some(slot) = self.pastes.queue.iter_mut().find(|part| matches!(part, Part::Waiting(id, _) if *id == ticket)) else {
            return;
        };
        let Part::Waiting(_, asked) = *slot else { unreachable!() };
        *slot = Part::Paste(text.unwrap_or_default(), asked);
        self.pastes.bytes += slot.cost() - 1;
        if self.pastes.bytes > PASTE_QUEUE_BYTES {
            return self.expire_paste(cx);
        }
        self.send_ready(cx);
    }

    fn send_ready(&mut self, cx: &mut Cx<Self>) {
        while !matches!(self.pastes.queue.front(), None | Some(Part::Waiting(..) | Part::Uploading(_))) {
            let part = self.pastes.queue.pop_front().unwrap();
            self.pastes.bytes -= part.cost();
            if let Some(hold) = &mut self.held {
                match &part {
                    Part::Paste(s, asked) if !s.is_empty() => hold.include_time(*asked),
                    Part::Key(_, _, pressed) => hold.include_time(*pressed),
                    _ => {}
                }
            }
            match part {
                Part::Waiting(..) | Part::Uploading(_) => unreachable!(),
                Part::Paste(s, _) if s.is_empty() => {}
                Part::Paste(s, _) => self.message(TermMsg::Paste(s), cx),
                // (A wheel turn is a gesture on what was shown as it turned: its arrows go
                // only where the wheel would be arrows now, else nothing does. The editor
                // gone, they recalled a command at the shell, and a Return behind ran it.)
                Part::Arrows(lines, shift) => {
                    if self.wheel_goes(shift) == Wheel::Arrows {
                        self.write_arrows(lines, cx);
                    }
                }
                Part::Key(bytes, None, _) => self.write_typed(bytes, None, cx),
                Part::Key(_, Some(mut key), _) => {
                    let k = term_keys::Key { name: &key.key, ctrl: key.ctrl, alt: key.alt, shift: key.shift };
                    if let Some(bytes) = term_keys::bytes(k, self.key_modes()) {
                        key.len = bytes.len() as u32;
                        self.write_typed(bytes, Some(key), cx);
                    }
                }
            }
        }
        self.check_paste_time(cx);
    }
}

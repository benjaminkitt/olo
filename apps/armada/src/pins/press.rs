//! What became of a person's press, said at the control pressed (request 109): a button,
//! a grid row's button, a tick. From the press: "Sending…" with a turning ring; then, from
//! the press its host keeps (every app of every person shows the same, after a restart
//! too), sent and waiting for its agent (the receipt's words), taken by its agent ("b-x
//! has had this since 10:04", the daemon's own fact), worked on (its agent's words, a bar
//! where it says how far), answered (its agent's words) or acted on (the pin set again);
//! or not sent, in the error's ink, the control on again to be pressed again.
//!
//! A control with `pressed` words (a kind's: a decision's "You chose {}", a plan's
//! "Approved by you", a job's "Stop asked") says them in place of its buttons while its
//! press stands, the press's state under them: the kind closes its own loop, and its
//! agent's data decides in the end.
//!
//! A press on the pin's own controls stands till its pin is set again; one on an item
//! among many (a grid's row, a tick) till its answer and a set after it, or till the item
//! shows it done: the pin set for another row isn't about it. The line at the pin's foot
//! says its latest press only where no control does.

use olo_armada_proto::{DeliveryStatus, PinPress, SendReceipt};

use super::*;

/// The ring and the busy mark beside a press's words, points across.
const MARK: f32 = 9.0;

/// A press this app made that its host doesn't show yet: on its way; sent, till its host
/// shows it (a host older than `PINS_ASK` keeps none: till its pin is set again, as apps
/// did before); refused, said at its control (on again) till it is pressed again or its pin
/// is set again.
pub(crate) struct Local {
    pub(super) of: PinOf,
    /// The pin's owner at the press: who it is sent to.
    pub(super) owner: String,
    /// The control: its action, and its grid's row (the grid's place, its key).
    pub(super) action: String,
    pub(super) row: Option<(usize, String)>,
    /// Its button's id: a press of the pin's own controls says "Sending…" on it.
    pub(super) button: String,
    /// The press as its host would keep it: by this person, now; its receipt once the host
    /// says it went; why not, where it didn't.
    pub(super) press: PinPress,
    /// The pin's stamps at the press: set again since, a press kept here ends.
    pub(super) stamps: (i64, i64),
    /// The host's presses of the pin at the press, by id: one on the control not among
    /// them is this one, shown by its host.
    pub(super) before: Vec<String>,
    /// Asked, and not answered yet.
    pub(super) asking: bool,
    /// The pin's fields whose words went with it, by their ids, emptied once it is sent.
    pub(super) empties: Vec<String>,
}

/// The press a control shows, as it is now: its host's, or this app's own.
#[derive(Clone)]
pub(super) struct At {
    pub(super) press: PinPress,
    /// This app's own (on its way while `asking`): not its host's yet.
    pub(super) local: Option<bool>,
}

impl At {
    fn asking(&self) -> bool {
        self.local == Some(true)
    }
}

/// The mark before a press's words.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    None,
    /// Seen happening: on its way, or its agent's words of work with no figure.
    Turning,
    /// With its agent, nothing said yet: the kit's still busy mark.
    Busy,
    /// Its agent's work, `done` of `of`.
    Bar(u32, u32),
}

/// What is said of a press at its control.
struct Said {
    mark: Mark,
    text: String,
    /// Its agent's words: in the primary ink.
    agents: bool,
    /// Not sent: in the error's ink.
    error: bool,
}

/// When `pin` was last set, its view or its data.
fn changed(pin: &PinInfo) -> i64 {
    pin.updated_at.max(pin.data_updated_at)
}

/// Whether `press` is on the control of `action`, in grid row `row` where it is in one (a
/// press from an older app, of no grid, on that row of every grid).
fn on_control(press: &PinPress, action: &str, row: Option<(usize, &str)>) -> bool {
    press.action == action
        && match row {
            Some((grid, key)) => press.row.as_deref() == Some(key) && press.grid.is_none_or(|g| g as usize == grid),
            None => press.row.is_none(),
        }
}

impl PinsPane {
    /// A press of `pin`'s own controls (no grid row's) on its way: its button's id. Every
    /// control of the pin is off meanwhile: one press at a time.
    pub(super) fn sending_on(&self, pin: &PinInfo) -> Option<&str> {
        self.locals.values().find(|l| self.is_of(&l.of, pin) && l.asking && l.row.is_none()).map(|l| l.button.as_str())
    }

    /// The press the control of `action` (in grid row `row`) shows: this app's own where
    /// it has one, else its host's latest on it. None in a pin drawn for its agent, which
    /// is as its data says.
    pub(super) fn press_on(&self, pin: &PinInfo, action: &str, row: Option<(usize, &str)>) -> Option<At> {
        if self.decided.is_some() {
            return None;
        }
        let own = self.locals.values().find(|l| self.is_of(&l.of, pin) && l.action == action && l.row.as_ref().map(|(g, k)| (*g, k.as_str())) == row);
        if let Some(own) = own {
            return Some(At { press: own.press.clone(), local: Some(own.asking) });
        }
        pin.presses.iter().rev().find(|p| on_control(p, action, row)).map(|p| At { press: p.clone(), local: None })
    }

    /// The latest press on grid row `key` of the pin's grid at `grid`, on any of its
    /// buttons: this app's own first.
    pub(super) fn row_press(&self, pin: &PinInfo, grid: usize, key: &str) -> Option<At> {
        if self.decided.is_some() {
            return None;
        }
        let own = self.locals.values().filter(|l| self.is_of(&l.of, pin) && l.row.as_ref().is_some_and(|(g, k)| *g == grid && k == key)).max_by_key(|l| l.press.at);
        if let Some(own) = own {
            return Some(At { press: own.press.clone(), local: Some(own.asking) });
        }
        pin.presses.iter().rev().find(|p| p.row.as_deref() == Some(key) && p.grid.is_none_or(|g| g as usize == grid)).map(|p| At { press: p.clone(), local: None })
    }

    /// Whether `at` still stands at its control, holding it (off, or said in its `pressed`
    /// words): from the press till it ends. An item's (a grid's row, a tick:
    /// `PinPress::of_an_item`, as the host reads it for its reminder) ends once its item was
    /// acted on, which a host of `PINS_FEEDBACK` keeps (`PinPress::acted`: it stays ended as
    /// the item changes again), and an older one doesn't (then: while its item shows it,
    /// `done`, a tick as the person ticked it); or with its answer and the pin set after it.
    /// One of the pin's own controls ends as the pin is set again after it (unless its agent
    /// said after that set that it is working on it). Not sent, it holds nothing: the control
    /// can be pressed again. This app's own stands till its host shows it.
    pub(super) fn stands(&self, pin: &PinInfo, at: &At, done: bool) -> bool {
        let press = &at.press;
        if press.not_sent() {
            return false;
        }
        if at.local.is_some() {
            return true;
        }
        let changed = changed(pin);
        if press.of_an_item() {
            let acted = if self.acts_kept { press.acted.is_some() } else { done };
            !acted && !press.answer.as_ref().is_some_and(|a| changed > a.at)
        } else {
            !(changed > press.at && press.working.as_ref().is_none_or(|w| w.at < changed))
        }
    }

    /// Whether what became of `at` is said at its control: while it stands; this app's
    /// own; not sent, till the pin is set again; answered, till the pin is set after its
    /// answer; and the pin's latest press, as its record (what the line at its foot said),
    /// but an item's acted on once the pin is set again after that: its item may have
    /// changed since (a checklist reset), and the line would say that set.
    fn says(pin: &PinInfo, at: &At, stands: bool) -> bool {
        let changed = changed(pin);
        if !stands && at.local.is_none() && at.press.acted.is_some_and(|acted| changed > acted) {
            return false;
        }
        stands
            || at.local.is_some()
            || pin.presses.last().is_some_and(|p| p.id == at.press.id)
            || at.press.answer.as_ref().is_some_and(|a| changed <= a.at)
            || (at.press.not_sent() && changed <= at.press.at)
    }

    /// What is said of `at` on `pin`, from its host's facts: on its way; not sent; its
    /// agent's answer; its agent's words of work; the pin set again (acted on); given its
    /// agent and unanswered past its turn's end (reminded); given it; the receipt's words
    /// where it waits; sent.
    fn said_of(&self, pin: &PinInfo, at: &At, stands: bool) -> Said {
        let press = &at.press;
        let h24 = olo_kit::when::twenty_four_hour();
        let time = |ms: i64| olo_kit::when::time(ms / 1000, h24);
        // (What its host gives to show, cleaned here: an older host, or another's, isn't
        // held to this daemon's bounds.)
        let words = |text: &str| clean(text, olo_armada_proto::PIN_WORDS_MOST);
        let handle = |name: &str| clean(name, olo_armada_proto::presence::HANDLE_MOST);
        let owner = handle(&pin.owner);
        let plain = |text: String| Said { mark: Mark::None, text, agents: false, error: false };
        if at.asking() {
            return Said { mark: Mark::Turning, text: olo_kit::words::tr("Sending…").to_owned(), agents: false, error: false };
        }
        let failed = press.failed.clone().or_else(|| match press.receipt.as_ref().map(|r| &r.status) {
            Some(DeliveryStatus::Failed { reason }) => Some(reason.clone()),
            _ => None,
        });
        if let Some(why) = failed {
            return Said { mark: Mark::None, text: olo_kit::tr!("Not sent to {} at {}: {}", owner, time(press.at), words(&why)), agents: false, error: true };
        }
        if let Some(answer) = &press.answer {
            return Said { mark: Mark::None, text: format!("{}: {} · {}", handle(&answer.by), words(&answer.text), time(answer.at)), agents: true, error: false };
        }
        if let Some(working) = press.working.as_ref().filter(|_| stands) {
            let mark = match (working.done, working.of) {
                (Some(done), Some(of)) if of > 0 => Mark::Bar(done.min(of), of),
                _ => Mark::Turning,
            };
            return Said { mark, text: format!("{}: {}", handle(&working.by), words(&working.text)), agents: true, error: false };
        }
        if !stands {
            return plain(olo_kit::tr!("{} updated this pin at {}.", owner, time(changed(pin))));
        }
        if let Some(since) = press.taken {
            if press.reminded.is_some() {
                return plain(olo_kit::tr!("{} has had this since {} and hasn’t answered.", owner, time(since)));
            }
            return Said { mark: Mark::Busy, text: olo_kit::tr!("{} has had this since {}.", owner, time(since)), agents: false, error: false };
        }
        let with = (press.files > 0).then(|| olo_kit::words::count(u64::from(press.files), "1 file", "{n} files"));
        match &press.receipt {
            Some(receipt) if !matches!(receipt.status, DeliveryStatus::Delivered | DeliveryStatus::TargetMoved { .. }) => {
                let receipt = SendReceipt { handle: handle(&receipt.handle), ..receipt.clone() };
                // (Its owner's program and whether it runs, where the app lists it; else
                // words that say neither.)
                let (said, _) = match self.owners.get(&pin.owner) {
                    Some(&(cli, running)) => crate::message_row::receipt_said(&receipt, cli, running),
                    None => crate::message_row::receipt_said_unlisted(&receipt),
                };
                plain(match &with {
                    Some(with) => format!("{said} · {with} · {}", time(press.at)),
                    None => format!("{said} · {}", time(press.at)),
                })
            }
            _ => plain(match &with {
                Some(with) => olo_kit::tr!("Sent to {} at {}, with {}.", owner, time(press.at), with),
                None => olo_kit::tr!("Sent to {} at {}.", owner, time(press.at)),
            }),
        }
    }

    /// What became of `at`, said at its control `width` across, where it is said
    /// ([`Self::says`]): its words, small, wrapped, its mark before them (a turning ring,
    /// the still busy mark) or a bar under them with its figure; an error in the error's
    /// ink, said once. Marked said, so the pin's foot doesn't say it again.
    pub(super) fn press_said(&mut self, pin: &PinInfo, at: &At, stands: bool, width: f32) -> Option<Element> {
        if !Self::says(pin, at, stands) {
            return None;
        }
        self.said_at.insert(if at.local.is_some() { String::new() } else { at.press.id.clone() });
        let said = self.said_of(pin, at, stands);
        if said.error {
            return Some(olo_kit::widgets::inline_error(said.text));
        }
        let words = self.set.note(said.text).dim(!said.agents).wrap(true);
        let line = match said.mark {
            Mark::Turning | Mark::Busy => {
                let mark = if said.mark == Mark::Turning { olo_kit::widgets::turning_of(MARK) } else { olo_kit::widgets::busy_of(MARK) };
                // (The mark at the middle of the first line's height: beside a wrapped
                // paragraph, at its top.)
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(m::TIGHT))
                    .w_full()
                    .child(div().h(px(m::LABEL_ROW)).flex().items_center().flex_shrink_0().child(mark))
                    .child(div().flex_1().min_w_0().child(words))
                    .into_element()
            }
            Mark::Bar(done, of) => {
                let bar = self.bar_with_figure(String::new(), olo_kit::tr!("{} of {}", done, of), done as f32 / of as f32, width, &pin.title, None, "");
                div().flex().flex_col().gap(px(2.0)).w_full().child(words).child(bar).into_element()
            }
            Mark::None => words.into_element(),
        };
        Some(line)
    }

    /// The words a control with `pressed` (`block`'s) says in its place while its press
    /// stands: the view's, in the person's language where they are the app's (a block marked
    /// so, or any of a kind's view, the host's own: a decision's choices are the agent's
    /// words, so its buttons aren't marked), its label in place of `{}`; of another person's
    /// press, that they pressed it.
    pub(super) fn pressed_words(&self, pin: &PinInfo, block: &Value, label: &str, press: &PinPress) -> Option<String> {
        let raw = block.get("pressed").and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty())?;
        let theirs = !press.by.is_empty() && self.me.as_deref().is_some_and(|me| me != press.by);
        if theirs {
            return Some(olo_kit::tr!("{} pressed {}", clean(&press.by, olo_armada_proto::presence::HANDLE_MOST), label));
        }
        let own = if blocks::app_words(block) || pin.kind.is_some() { olo_kit::words::lookup(raw).unwrap_or(raw) } else { raw };
        Some(clean(&own.replacen("{}", label, 1), MOST_ITEM))
    }

    /// `pressed`'s words and what became of the press under them, in place of the buttons
    /// pressed among (a decision's choices, a plan's Approve and Ask for Changes, a job's
    /// Stop), `width` across.
    pub(super) fn pressed_in_place(&mut self, pin: &PinInfo, words: String, at: &At, said: bool, width: f32) -> Element {
        let mut col = div().flex().flex_col().gap(px(2.0)).w_full().child(StringView::new(words).wrap(true));
        if said && let Some(line) = self.press_said(pin, at, true, width) {
            col = col.child(line);
        }
        col.into_element()
    }

    /// This app's presses its host now shows, or whose pins were set again since (or are
    /// gone), let go: the host's press is shown in their place. `pins` are the project's shown,
    /// and say nothing of another's.
    pub(super) fn locals_settled(&mut self, pins: &[PinInfo]) {
        let mut locals = std::mem::take(&mut self.locals);
        locals.retain(|_, own| {
            if !self.is_here(&own.of) {
                return true;
            }
            let Some(pin) = pins.iter().find(|p| self.is_of(&own.of, p)) else { return false };
            if own.asking {
                return true;
            }
            let row = own.row.as_ref().map(|(g, k)| (*g, k.as_str()));
            let shown = pin.presses.iter().any(|p| !own.before.contains(&p.id) && on_control(p, &own.action, row));
            !shown && (pin.updated_at, pin.data_updated_at) == own.stamps
        });
        self.locals = locals;
    }

    /// A press of `pin`'s control (`action`, in grid row `row`), made now: on its way, its
    /// serial. A refused one of that control before it goes. Sent, it `empties` those fields.
    pub(super) fn local_press(&mut self, pin: &PinInfo, action: &str, row: Option<(usize, String)>, button: String, ticked: Option<bool>, empties: Vec<String>) -> u64 {
        let of = self.of(pin);
        self.locals.retain(|_, l| !(l.of == of && l.action == action && l.row == row));
        self.serial += 1;
        let press = PinPress {
            action: action.to_owned(),
            row: row.as_ref().map(|(_, k)| k.clone()),
            grid: row.as_ref().map(|(g, _)| u32::try_from(*g).unwrap_or(u32::MAX)),
            ticked,
            by: self.me.clone().unwrap_or_default(),
            at: olo_armada_proto::now_ms(),
            ..Default::default()
        };
        let local = Local {
            of,
            owner: pin.owner.clone(),
            action: action.to_owned(),
            row,
            button,
            press,
            stamps: (pin.updated_at, pin.data_updated_at),
            before: pin.presses.iter().map(|p| p.id.clone()).collect(),
            asking: true,
            empties,
        };
        self.locals.insert(self.serial, local);
        self.serial
    }

    /// The host's answer to press `serial`: sent (its receipt, where the host gave one),
    /// refused (kept as not sent, `PIN_PRESS_NOT_SENT`, or not kept at all), or lost with
    /// the connection: said at the control, which is on again where it didn't go.
    pub(super) fn local_answered(&mut self, serial: u64, sent: &Result<Option<SendReceipt>, Option<(String, String)>>, pins: &[PinInfo]) {
        let Some(own) = self.locals.get_mut(&serial) else { return };
        own.asking = false;
        match sent {
            Ok(receipt) => own.press.receipt = Some(receipt.clone().unwrap_or_else(|| SendReceipt::new(own.owner.clone(), DeliveryStatus::Delivered, ""))),
            Err(Some((_, why))) => own.press.failed = Some(why.clone()),
            Err(None) => own.press.failed = Some(olo_kit::words::tr("olo-armadad didn’t answer").to_owned()),
        }
        self.locals_settled(pins);
    }
}

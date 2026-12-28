//! The edit handler reports a number or none as the user types.
//! The change handler waits for Return, a step or blur.
//! A second step can arrive before the worker reports the first.

use super::*;
use olo_kit::{InteractiveElement as _, KeyDownEvent};

#[derive(Default)]
pub(super) struct Stepper {
    from: i64,
    to: i64,
    step: i64,
    value: i64,
    submitted: Option<(u64, Option<i64>)>,
    live: bool,
    invalid: bool,
    rejected: bool,
    decrease: bool,
    increase: bool,
}

impl Stepper {
    pub(super) fn update(&mut self, node: &Node, text: &str, composing: bool) {
        let int = |key: &str| node.props.get(key).and_then(serde_json::Value::as_i64).unwrap_or_default();
        self.from = int("from");
        self.to = int("to");
        self.step = int("step");
        self.value = int("value");
        self.live = node.flag("live");
        self.rejected &= self.live;
        // A preedit can disappear without a Changed event.
        if !self.live || !composing {
            self.buttons(self.parse(text));
        }
    }

    // Only a change at a limit needs to redraw anything outside the field.
    fn buttons(&mut self, typed: Option<i64>) -> bool {
        let before = (self.decrease, self.increase);
        let value = typed.unwrap_or_else(|| self.current());
        self.invalid = self.live && typed.is_none();
        self.decrease = !self.invalid && value > self.from;
        self.increase = !self.invalid && value < self.to;
        before != (self.decrease, self.increase)
    }

    pub(super) fn published(&mut self, serial: u64, retry: bool) {
        if self.submitted.is_some_and(|(sent, _)| sent <= serial) {
            self.submitted = None;
            // A later edit can already be waiting for room in the queue.
            self.rejected |= retry && self.live;
        }
    }

    pub(super) fn repeat_serial(&self) -> Option<u64> {
        if self.rejected { Some(u64::MAX) } else { self.submitted.map(|(sent, _)| sent) }
    }

    pub(super) fn needs_retry(&self, preedit: Option<&str>) -> bool {
        // A saved composition reopens as ordinary text. Its validity may
        // differ from the last number or invalid entry the app received.
        self.live && (self.rejected || self.submitted.is_some() || preedit.is_some_and(|text| self.parse(text).is_none() != self.invalid))
    }

    pub(super) fn retry_on_request(&mut self) {
        self.rejected = true;
    }

    pub(super) fn failed(&mut self, serial: u64) {
        if self.submitted.is_some_and(|(sent, _)| sent == serial) {
            self.submitted = None;
            self.rejected = self.live;
        }
    }

    fn current(&self) -> i64 {
        self.submitted.and_then(|(_, value)| value).unwrap_or(self.value)
    }

    fn parse(&self, text: &str) -> Option<i64> {
        text.trim().parse().ok().filter(|n| (self.from..=self.to).contains(n))
    }

    fn next(&self, value: i64, increase: bool) -> i64 {
        if increase { value.saturating_add(self.step).min(self.to) } else { value.saturating_sub(self.step).max(self.from) }
    }
}

pub(super) fn field(node: &Node, text: &str, cx: &mut Cx<Window>) -> Child<TextField> {
    let key = node.key.clone();
    let field = text_field(cx, |f| f.align(text_field::Align::Center).no_controls().with_text(text));
    let source = field.downgrade();
    cx.subscribe(&field, move |w: &mut Window, event: &TextFieldEvent, cx| {
        let Some(Input { child: ChildInput::Line(field), stepper: Some(stepper), pending, .. }) = w.controls.inputs.fields.get_mut(&key) else { return };
        if field.downgrade() != source {
            return;
        }
        match event {
            TextFieldEvent::Changed => {
                let f = field.read(cx);
                if stepper.live && (!f.enabled() || f.is_composing()) {
                    return;
                }
                let typed = stepper.parse(f.text());
                let previous = (!stepper.invalid).then(|| stepper.current());
                let notify = stepper.live && (stepper.rejected || typed != previous);
                let canonical = stepper.live && typed.is_some_and(|n| n.to_string() == f.text());
                *pending = if canonical && !notify { stepper.submitted.map(|(serial, _)| serial) } else { Some(u64::MAX) };
                if stepper.buttons(typed) {
                    cx.invalidate();
                }
                w.count_edited(&key);
                if notify {
                    let _ = w.send_count(&key, typed, !canonical, cx);
                }
            }
            TextFieldEvent::Entered => {
                w.finish_count(&key, Commit::Enter, cx);
            }
            TextFieldEvent::Typed(_) => {}
        }
    });
    field
}

impl Inputs {
    pub(crate) fn stepper_field(&self, node: &Node, cx: &mut Cx<Window>) -> Element {
        let ChildInput::Line(field) = &self.fields[&node.key].child else { return div() };
        let owner = cx.view_ref();
        let blur = node.key.clone();
        let key = node.key.clone();
        TextControl::new(cx, field)
            .into_element()
            .on_focus_changed(move |within, cx| {
                if !within {
                    let key = blur.clone();
                    owner.update(cx, move |w, cx| {
                        w.finish_count(&key, Commit::Blur, cx);
                    });
                }
            })
            .on_key_down(cx.listener(move |w, event: &KeyDownEvent, cx| {
                let k = &event.keystroke;
                if !k.composing && !k.modifiers.modified() && matches!(k.key.as_str(), "up" | "down") && w.step_entry(&key, k.key == "up", cx) {
                    cx.stop_propagation();
                }
            }))
    }

    pub(crate) fn can_step(&self, node: &Node, increase: bool, cx: &WindowCx) -> bool {
        self.step_enabled(&node.key, increase, cx).unwrap_or(false)
    }

    fn step_enabled(&self, key: &str, increase: bool, cx: &WindowCx) -> Option<bool> {
        let Input { child: ChildInput::Line(field), stepper: Some(stepper), .. } = self.fields.get(key)? else { return None };
        Some(field.read(cx).enabled() && if increase { stepper.increase } else { stepper.decrease })
    }

    pub(crate) fn step_command<'a>(&self, key: &'a str, cx: &WindowCx) -> Option<(&'a str, bool, bool)> {
        let (parent, part) = key.rsplit_once('/')?;
        let increase = match part {
            "decrease" => false,
            "increase" => true,
            _ => return None,
        };
        Some((parent, increase, self.step_enabled(parent, increase, cx)?))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Commit {
    Blur,
    Enter,
    Action,
    Step(bool),
}

impl Window {
    // A draft can change several times before the worker sees any of it.
    fn count_edited(&mut self, key: &str) {
        let order = self.edit_order();
        if let Some(input) = self.controls.inputs.fields.get_mut(key) {
            input.edited_at = order;
        }
    }

    pub(crate) fn step_entry(&mut self, key: &str, increase: bool, cx: &mut Cx<Self>) -> bool {
        // Stepping a draft submits the new value once, even after a failed blur.
        if !self.controls.inputs.fields.get(key).is_some_and(|i| i.child.focused(cx))
            && let Some((other, _)) = self.controls.inputs.fields.iter().find(|(_, i)| i.stepper.is_some() && i.child.focused(cx))
            && self.commit_count(&other.clone(), cx).is_err()
        {
            return false;
        }
        self.finish_count(key, Commit::Step(increase), cx)
    }

    pub(super) fn commit_count(&mut self, key: &str, cx: &mut Cx<Self>) -> Result<Option<u64>, ()> {
        let Some(input) = self.controls.inputs.fields.get(key) else { return Ok(None) };
        if input.child.composing(cx) {
            return Err(());
        }
        // Once the app knows the draft is invalid it can still offer Back
        // and Cancel. A rejected notification leaves it with the old number.
        if let Some(stepper) = &input.stepper
            && stepper.invalid
        {
            if stepper.rejected {
                let serial = self.send_count(key, None, true, cx).ok_or(())?;
                return Ok(Some(serial));
            }
            return Ok(stepper.submitted.map(|(serial, _)| serial));
        }
        if input.pending != Some(u64::MAX) {
            return Ok(input.pending);
        }
        if !self.finish_count(key, Commit::Action, cx) {
            return Err(());
        }
        Ok(self.controls.inputs.fields.get(key).and_then(|i| i.pending))
    }

    fn finish_count(&mut self, key: &str, how: Commit, cx: &mut Cx<Self>) -> bool {
        let Some(Input { child: ChildInput::Line(field), stepper: Some(stepper), pending, .. }) = self.controls.inputs.fields.get_mut(key) else { return false };
        let f = field.read(cx);
        if f.is_composing() || (how == Commit::Blur && field.is_focused(cx)) {
            return false;
        }
        let enabled = f.enabled();
        let typed = stepper.parse(f.text());
        // A field can return after a resize while its change is still queued.
        if stepper.submitted.is_none()
            && let Some(serial) = *pending
            && serial != u64::MAX
        {
            stepper.submitted = Some((serial, typed));
        }
        let previous = stepper.current();
        if how == Commit::Blur {
            if !f.text().is_empty() && f.selection() == (0..f.text().len()) {
                field.update(cx, |f, cx| f.caret_to_end(cx));
            }
            if *pending != Some(u64::MAX) || (stepper.live && (stepper.rejected || typed != Some(previous))) {
                return true;
            }
        }
        if !enabled || (stepper.live && typed.is_none()) {
            return false;
        }
        let value = match (how, typed) {
            (Commit::Step(increase), Some(value)) => stepper.next(value, increase),
            _ => typed.unwrap_or(previous),
        };
        if matches!(how, Commit::Step(_)) {
            field.focus(cx);
        }
        let select = how != Commit::Blur && (how != Commit::Action || field.is_focused(cx));
        let changed = value != previous || stepper.rejected;
        // A failed edit should leave the original spelling available for retry.
        let wait = stepper.live && !matches!(how, Commit::Step(_)) && (changed || stepper.submitted.is_some());
        let reading = value.to_string();
        field.update(cx, |f, cx| {
            if !wait && f.text() != reading {
                if matches!(how, Commit::Step(_)) && typed.is_some() {
                    f.set_text_undoable(&reading, cx);
                } else {
                    f.set_text(reading, cx);
                }
            }
            if select {
                f.select_all_text(cx);
            }
        });
        if stepper.buttons(Some(value)) {
            cx.invalidate();
        }
        if !changed {
            *pending = stepper.submitted.map(|(sent, _)| sent);
        } else {
            *pending = Some(u64::MAX);
            if matches!(how, Commit::Step(_)) {
                self.count_edited(key);
            }
            if self.send_count(key, Some(value), false, cx).is_none() {
                return false;
            }
        }
        if how == Commit::Enter && typed.is_some() {
            self.invoke(key, "enter", vec![], cx);
        }
        how != Commit::Action || typed.is_some()
    }

    fn send_count(&mut self, key: &str, value: Option<i64>, keep_text: bool, cx: &mut Cx<Self>) -> Option<u64> {
        let serial = self.submit_change(key, value, cx);
        let Some(Input { stepper: Some(stepper), pending, .. }) = self.controls.inputs.fields.get_mut(key) else { return None };
        let Some(serial) = serial else {
            stepper.rejected = stepper.live;
            return None;
        };
        stepper.submitted = Some((serial, value));
        stepper.rejected = false;
        *pending = Some(if keep_text { u64::MAX } else { serial });
        Some(serial)
    }
}

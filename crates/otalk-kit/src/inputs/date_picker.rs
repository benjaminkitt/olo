//! The editable text and the calendar cursor belong to the field. The
//! app gets one Date or none, even when the draft is still incomplete.

use super::*;
use std::{cell::Cell, rc::Rc};

use olo_kit::{
    FocusHandle, InteractiveElement as _, LocalWindow, ViewRef,
    widgets::month::{Day, MonthAction, MonthPicker, MonthPopup},
};
use serde_json::Value;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SavedDate {
    cursor: String,
    pub(super) month_focus: bool,
    // An accepted spelling such as “29 Feb” can mean a different day
    // after New Year. Only restore it alongside the day the app accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted: Option<String>,
    // A short date can change meaning before the app accepts it.
    // Browsing moves the cursor independently of that date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<String>,
    // The app's value before an unresolved edit. An empty string means
    // the app had no day. Older snapshots omitted this information.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline: Option<String>,
    // An invalid spelling can already have cleared the app's day. If the
    // app now has a different date, show that date on restore.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cleared: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unconfirmed: bool,
}

impl SavedDate {
    pub(super) fn unfinished(cursor: String) -> Self {
        Self { cursor, month_focus: false, accepted: None, pending: None, baseline: None, cleared: true, unconfirmed: true }
    }
}

pub(super) struct Picker {
    month: MonthPicker,
    focus: FocusHandle,
    restore_focus: Rc<Cell<bool>>,
    popup: Option<LocalWindow<MonthPopup>>,
    model: Option<Day>,
    submitted: Option<(u64, Option<Day>)>,
    draft: bool,
    problem: Option<Problem>,
    confirm: bool,
    language: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Problem {
    Invalid,
    Early,
    Late,
}

fn day(node: &Node, property: &str) -> Option<Day> {
    Day::parse_iso(node.string(property))
}

fn allowed(node: &Node) -> std::ops::RangeInclusive<Day> {
    day(node, "earliest").unwrap_or(Day::new(53, 6, 19))..=day(node, "latest").unwrap_or(Day::new(9909, 12, 7))
}

fn shown(day: Option<Day>) -> String {
    day.map(|d| d.date(true, true)).unwrap_or_default()
}

impl Picker {
    pub(super) fn new(node: &Node) -> Self {
        let model = day(node, "value");
        let today = day(node, "today").unwrap_or(Day::new(1970, 1, 1));
        let month =
            MonthPicker { name: "".into(), today, selected: model, cursor: model.unwrap_or(today), range: allowed(node), marks: Rc::from([]), mark: "".into(), enabled: false, unlabelled: false };
        Self {
            month,
            focus: FocusHandle::new(),
            restore_focus: Rc::default(),
            popup: None,
            model,
            submitted: None,
            draft: false,
            problem: None,
            confirm: false,
            language: olo_kit::words::current().code,
        }
    }

    fn parse(&self, text: &str) -> Result<Option<Day>, Problem> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        let day = Day::parse_entry(text, self.month.today.year).ok_or(Problem::Invalid)?;
        self.validate(day)
    }

    fn validate(&self, day: Day) -> Result<Option<Day>, Problem> {
        let (first, last) = (*self.month.range.start(), *self.month.range.end());
        if day < first {
            return Err(Problem::Early);
        }
        if day > last {
            return Err(Problem::Late);
        }
        Ok(Some(day))
    }

    fn read(&mut self, text: &str) -> Option<Day> {
        self.confirm = false;
        let result = self.parse(text);
        self.problem = result.err();
        result.ok().flatten()
    }

    fn explanation(&self) -> Option<String> {
        Some(match self.problem? {
            Problem::Invalid => olo_kit::tr!("Enter a valid date.").to_owned(),
            Problem::Early => olo_kit::tr!("Use {} or a later date.", self.month.range.start().date(true, true)),
            Problem::Late => olo_kit::tr!("Use {} or an earlier date.", self.month.range.end().date(true, true)),
        })
    }

    fn current(&self) -> Option<Day> {
        self.submitted.map_or(self.model, |(_, date)| date)
    }

    // The date we sent can still be in flight when the language
    // or year changes. Keep the day the text meant when typed.
    fn accepted(&self) -> Option<Day> {
        self.current().filter(|day| self.draft && !self.confirm && self.problem.is_none() && self.month.selected == Some(*day))
    }

    fn show_model(&mut self, day: Option<Day>) {
        self.draft = false;
        self.problem = None;
        self.confirm = false;
        self.month.selected = day;
        self.month.cursor = day.unwrap_or(self.month.today);
    }

    fn recheck(&mut self, text: &str, accepted: Option<Day>, unconfirmed: bool) {
        let date = self.read(text);
        if let Some(day) = accepted {
            // Keep the spelling when it still means the same day. If it
            // doesn't, show the full date in the current language.
            self.draft = date == Some(day);
            self.problem = None;
            self.month.selected = self.current();
        } else if unconfirmed && date.is_some() && date != self.current() {
            // A limit may have changed at midnight. Wait for an explicit
            // edit or confirmation before sending a new date to the app.
            self.confirm = true;
            self.month.selected = self.current();
        } else {
            self.month.selected = date;
        }
    }

    fn recheck_field(&mut self, field: &mut TextField, accepted: Option<Day>, unconfirmed: bool, pending: Option<Day>, cx: &mut Cx<TextField>) {
        if accepted.is_none()
            && !unconfirmed
            && let Some(day) = pending
            && Day::parse_entry(field.text(), self.month.today.year) != Some(day)
        {
            field.set_text(day.date(true, true), cx);
        }
        self.recheck(field.text(), accepted, unconfirmed);
    }

    pub(super) fn in_month(&self, cx: &WindowCx) -> bool {
        self.month.enabled && self.focus.is_focused(cx)
    }

    pub(super) fn enabled(&self) -> bool {
        self.month.enabled
    }

    pub(super) fn needs_correction(&self) -> bool {
        self.problem.is_some() || self.confirm
    }

    pub(super) fn close(&mut self, cx: &mut WindowCx) {
        if let Some(popup) = self.popup.take() {
            popup.close(cx);
        }
    }

    pub(super) fn rejected(&mut self, serial: u64, pending: &mut Option<u64>) {
        // A newer edit may still be local because the window queue was
        // full. Retire the old submission before the next frame arrives.
        let sent = self.submitted.is_some_and(|(n, _)| n == serial);
        if sent {
            self.submitted = None;
        }
        if *pending != Some(serial) && !(sent && *pending == Some(u64::MAX)) {
            return;
        }
        self.draft = true;
        // Recheck the day now in the field. The earlier action may
        // have tightened a limit or the user may have typed again.
        if let Some(day) = self.month.selected
            && let Err(reason) = self.validate(day)
        {
            self.problem = Some(reason);
            self.month.selected = None;
        }
        // Keep the error and spelling even when the app already has the
        // cleared value. Retrying that change would run the handler twice.
        *pending = (self.month.selected != self.model).then_some(u64::MAX);
    }

    pub(super) fn published(&mut self, serial: u64) {
        if let Some((_, date)) = self.submitted.filter(|(sent, _)| *sent <= serial) {
            self.model = date;
            self.submitted = None;
        }
    }

    fn update(&mut self, node: &Node, serial: u64) -> bool {
        let next = day(node, "value");
        self.month.today = day(node, "today").unwrap_or(self.month.today);
        self.published(serial);
        // Keep the spelling of a date we sent ourselves. A change from
        // the app, such as starting a new entry, replaces the draft.
        let replaced = self.submitted.is_none() && self.model != next;
        if replaced {
            self.show_model(next);
        }
        self.model = next;
        self.language = olo_kit::words::current().code;
        if !self.draft {
            self.month.selected = self.current();
        }
        self.month.name = node.label().to_owned().into();
        self.month.range = allowed(node);
        self.month.enabled = node.callbacks.contains_key("change") && !node.flag("away");
        self.month.unlabelled = node.flag("hidden");
        self.month.mark = match node.string("mark").trim() {
            "" => olo_kit::tr!("Marked").into(),
            label => label.to_owned().into(),
        };
        let marks = node.props.get("marks").and_then(Value::as_array).into_iter().flatten().filter_map(|d| Day::parse_iso(d.as_str()?));
        if !self.month.marks.iter().copied().eq(marks.clone()) {
            self.month.marks = marks.collect();
        }
        replaced
    }
}

pub(super) fn field(node: &Node, picker: &Picker, cx: &mut Cx<Window>) -> Child<TextField> {
    let key = node.key.clone();
    let field = text_field(cx, |f| f.no_controls().with_text(shown(picker.model)));
    let source = field.downgrade();
    let cancelled = key.clone();
    cx.subscribe(&field, move |w: &mut Window, _: &text_field::CompositionCancelled, cx| {
        let Some(Input { child: ChildInput::Line(field), date: Some(picker), pending, .. }) = w.controls.inputs.fields.get_mut(&cancelled) else { return };
        if field.downgrade() != source || field.read(cx).is_composing() {
            return;
        }
        // During composition the model and date limits can change. The
        // field restores the original spelling without emitting Changed.
        field.update(cx, |f, cx| {
            if picker.draft {
                picker.recheck_field(f, picker.accepted(), picker.needs_correction(), pending.and(picker.month.selected), cx);
            }
            if !picker.draft {
                let current = shown(picker.current());
                if f.text() != current {
                    f.set_text(current, cx);
                }
            }
        });
        cx.invalidate();
    });
    cx.subscribe(&field, move |w: &mut Window, event: &TextFieldEvent, cx| {
        if matches!(event, TextFieldEvent::Changed) {
            w.edit_date(&key, source, None, cx);
        }
    });
    field
}

impl Input {
    pub(super) fn update_date(&mut self, node: &Node, saved: Option<&SavedField>, serial: u64, cx: &mut Cx<Window>) {
        let (Some(picker), ChildInput::Line(field)) = (&mut self.date, &self.child) else { return };
        let previous_range = picker.month.range.clone();
        let previous_year = picker.month.today.year;
        let previous_language = picker.language;
        let snapshot = saved.and_then(|s| s.date.as_ref());
        let accepted = if saved.is_some() { snapshot.and_then(|s| s.accepted.as_deref()).and_then(Day::parse_iso) } else { picker.accepted() };
        let unconfirmed = snapshot.map_or(picker.confirm || picker.problem.is_some(), |s| s.unconfirmed);
        let unlabelled = picker.month.unlabelled;
        if picker.update(node, serial) {
            // A new date from the app supersedes a rejected edit.
            self.pending = None;
        }
        let conflict = snapshot.is_some_and(|s| {
            if let Some(original) = &s.baseline {
                // A later date supplied by the app supersedes the retry.
                // If the submitted day arrived, keep the spelling only.
                Day::parse_iso(original) != picker.model && s.pending.as_deref().and_then(Day::parse_iso) != picker.model
            } else {
                (s.cleared || accepted.is_some()) && accepted != picker.model
            }
        });
        if conflict {
            picker.submitted = None;
            self.pending = None;
            picker.show_model(picker.model);
        }
        let saved = saved.filter(|_| !conflict);
        if let Some(saved_date) = snapshot.filter(|_| !conflict) {
            if let Some(date) = Day::parse_iso(&saved_date.cursor) {
                picker.month.cursor = date;
            }
            picker.restore_focus.set(saved_date.month_focus && picker.month.enabled);
        }
        field.update(cx, |f, cx| {
            if !picker.month.enabled && f.is_composing() {
                f.delete_marked_text(cx);
            }
            f.set_enabled(picker.month.enabled, cx);
            f.set_unlabelled(picker.month.unlabelled, cx);
            f.set_name(picker.month.name.clone(), cx);
            if !f.is_composing() {
                if let Some(draft) = saved.and_then(|s| s.draft.as_deref()) {
                    picker.draft = true;
                    f.set_text(draft.to_owned(), cx);
                }
                if picker.draft && (saved.is_some() || previous_range != picker.month.range || previous_year != picker.month.today.year || previous_language != picker.language) {
                    let pending = if saved.is_some() { snapshot.and_then(|s| s.pending.as_deref()).and_then(Day::parse_iso) } else { self.pending.and(picker.month.selected) };
                    picker.recheck_field(f, accepted, unconfirmed, pending, cx);
                    if saved.is_some() {
                        // Restore a pending edit locally. A reload must
                        // never call a handler a second time.
                        if let Some(sent) = self.pending.filter(|&n| n != u64::MAX) {
                            picker.submitted = Some((sent, picker.month.selected));
                        } else {
                            self.pending = (picker.month.selected != picker.current()).then_some(u64::MAX);
                        }
                    }
                }
                if !picker.draft {
                    let text = shown(picker.current());
                    if f.text() != text {
                        f.set_text(text, cx);
                    }
                }
                if let Some(saved) = saved {
                    let start = f.text().floor_char_boundary(saved.selection.start);
                    let end = f.text().floor_char_boundary(start.max(saved.selection.end));
                    f.set_selection(start..end, cx);
                }
            }
        });
        picker.month.cursor = picker.month.cursor.clamp(*picker.month.range.start(), *picker.month.range.end());
        if !picker.month.enabled || unlabelled != picker.month.unlabelled {
            picker.close(cx);
        } else if let Some(popup) = picker.popup
            && popup.update(cx, |p, cx| p.refresh(picker.month.clone(), cx)).is_none()
        {
            picker.popup = None;
        }
    }

    pub(super) fn save_date(&self, cx: &WindowCx) -> Option<SavedField> {
        let (Some(picker), ChildInput::Line(field)) = (&self.date, &self.child) else { return None };
        let month_focus = picker.focus.is_focused(cx);
        let composing = field.read(cx).is_composing();
        let settled = self.pending.is_none() && picker.submitted.is_none() && !composing;
        let pending = self.pending.and(picker.month.selected).filter(|_| !composing && !picker.needs_correction()).map(Day::iso);
        let accepted = picker.accepted().filter(|_| settled).map(Day::iso);
        let cleared = settled && picker.draft && picker.current().is_none();
        let baseline = self.pending.map(|_| picker.model.map(Day::iso).unwrap_or_default());
        let date = SavedDate { cursor: picker.month.cursor.iso(), month_focus, accepted, pending, baseline, cleared, unconfirmed: picker.needs_correction() };
        let focused = month_focus || field.is_focused(cx) || picker.popup.is_some_and(|p| p.is_open(cx));
        let raw = picker.draft || self.pending.is_some() || composing;
        Some(SavedField {
            identity: Some(self.identity),
            date: Some(Box::new(date)),
            retry_count: false,
            focused,
            draft: raw.then(|| field.read(cx).text().to_owned()),
            selection: field.read(cx).selection(),
            offset: None,
        })
    }
}

impl Inputs {
    pub(crate) fn single_date(&self, view: &View) -> bool {
        self.fields.values().any(|i| i.date.is_some()) && view.walk().filter(|n| n.kind == "DatePicker" && !n.flag("away")).take(2).count() == 1
    }

    pub(crate) fn close_months(&mut self, cx: &mut WindowCx) {
        for picker in self.fields.values_mut().filter_map(|i| i.date.as_mut()) {
            picker.close(cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn date_popup(&self, key: &str, cx: &WindowCx) -> Option<olo_kit::WindowHandle<MonthPopup>> {
        let popup = self.fields.get(key)?.date.as_ref()?.popup?;
        popup.is_open(cx).then(|| popup.handle(cx))
    }

    pub(crate) fn date_entry(&self, node: &Node, problem: bool, cx: &mut Cx<Window>) -> (Element, Option<String>, bool) {
        let Input { child: ChildInput::Line(field), date: Some(picker), .. } = &self.fields[&node.key] else { return (div(), None, false) };
        let confirm = picker.confirm && picker.month.enabled;
        let key = node.key.clone();
        let source = field.downgrade();
        let entry = TextControl::new(cx, field).error(problem || picker.problem.is_some()).into_element().capture_key_down(cx.listener(move |w: &mut Window, event: &olo_kit::KeyDownEvent, cx| {
            let k = &event.keystroke;
            if k.key != "enter" || k.composing || k.modifiers.modified() {
                return;
            }
            if event.is_held {
                // The app may own the original press and still need its release.
                cx.stop_propagation();
            } else if confirm {
                // A confirmation can remove its own field and leave the
                // window's default button under the next repeat.
                cx.capture_press(event);
                if w.controls.inputs.fields.get(&key).and_then(|i| i.date.as_ref()).is_some_and(|p| p.confirm) {
                    w.edit_date(&key, source, None, cx);
                }
            }
        }));
        (entry, picker.explanation(), confirm)
    }

    pub(crate) fn date_month(&self, node: &Node, inline: bool, cx: &mut Cx<Window>) -> Option<Element> {
        let Input { child: ChildInput::Line(field), date: Some(picker), .. } = &self.fields[&node.key] else { return None };
        let restore = picker.restore_focus.get();
        if !inline {
            if picker.month.enabled && (restore || picker.focus.is_focused(cx)) {
                field.focus(cx);
            }
            // The form can start folded, then open the month once its
            // action bar has been measured, all before its first paint.
            if restore {
                let pending = picker.restore_focus.clone();
                cx.after_flush(move |_| pending.set(false));
            }
            return None;
        }
        picker.restore_focus.set(false);
        let open = picker.popup.filter(|popup| popup.is_open(cx));
        if let Some(popup) = open {
            popup.close(cx);
        }
        if picker.month.enabled && (restore || open.is_some()) {
            picker.focus.focus(cx);
        }
        let action = month_listener(&node.key, field.downgrade(), cx);
        Some(picker.month.element(&picker.focus, cx, action))
    }
}

fn month_listener(key: &str, source: ViewRef<TextField>, cx: &Cx<Window>) -> impl Fn(&MonthAction, &mut WindowCx) + 'static {
    let key = key.to_owned();
    cx.listener(move |w: &mut Window, action: &MonthAction, cx| {
        let Some(Input { child: ChildInput::Line(field), date: Some(picker), .. }) = w.controls.inputs.fields.get_mut(&key) else { return };
        if !picker.month.enabled || field.downgrade() != source {
            return;
        }
        match action {
            MonthAction::Browse(day) => {
                picker.month.cursor = *day;
                cx.invalidate();
            }
            MonthAction::Cancel => field.focus(cx),
            MonthAction::Tab { back } => {
                field.focus(cx);
                cx.focus_next(*back);
            }
            MonthAction::Pick(day) => w.edit_date(&key, source, Some(*day), cx),
        }
    })
}

impl Window {
    pub(crate) fn enter_month(&mut self, key: &str, inline: bool, cx: &mut Cx<Self>) {
        if !self.component_node(key).is_some_and(|n| n.kind == "DatePicker" && n.callbacks.contains_key("change")) {
            return;
        }
        let Some(Input { child: ChildInput::Line(field), date: Some(picker), .. }) = self.controls.inputs.fields.get_mut(key) else { return };
        if !picker.month.enabled || field.read(cx).is_composing() {
            return;
        }
        if inline {
            picker.focus.focus(cx);
        } else {
            field.focus(cx);
            if picker.popup.is_some_and(|popup| popup.is_open(cx)) {
                picker.close(cx);
                return;
            }
            let action = month_listener(key, field.downgrade(), cx);
            let anchor = cx.listener_bounds();
            picker.popup = picker.month.clone().popup(cx, anchor, action);
        }
    }

    fn edit_date(&mut self, key: &str, source: ViewRef<TextField>, pick: Option<Day>, cx: &mut Cx<Self>) {
        let available = self.component_node(key).is_some_and(|n| n.kind == "DatePicker" && n.callbacks.contains_key("change"));
        if !available && pick.is_some() {
            return;
        }
        let Some(Input { child: ChildInput::Line(field), date: Some(picker), pending, .. }) = self.controls.inputs.fields.get_mut(key) else { return };
        if !picker.month.enabled || field.downgrade() != source || field.read(cx).is_composing() {
            return;
        }
        let before = picker.current();
        let previous_problem = picker.problem;
        let previous_confirm = picker.confirm;
        let date = if let Some(day) = pick {
            if !picker.month.range.contains(&day) {
                return;
            }
            picker.draft = false;
            picker.problem = None;
            picker.confirm = false;
            field.update(cx, |f, cx| {
                f.set_text_undoable(&shown(pick), cx);
                f.select_all_text(cx);
            });
            field.focus(cx);
            pick
        } else {
            picker.draft = true;
            picker.read(field.read(cx).text())
        };
        if let Some(day) = date {
            picker.month.cursor = day;
        }
        picker.month.selected = date;
        if previous_confirm || previous_problem != picker.problem || date != before || pick.is_some() {
            cx.invalidate();
        }
        let changed = before != date;
        *pending = if changed { Some(u64::MAX) } else { picker.submitted.map(|(sent, _)| sent) };
        let order = self.edit_order();
        if let Some(input) = self.controls.inputs.fields.get_mut(key) {
            input.edited_at = order;
        }
        if changed && available {
            let _ = self.send_date(key, date, cx);
        }
    }

    fn send_date(&mut self, key: &str, date: Option<Day>, cx: &mut Cx<Self>) -> Option<u64> {
        let serial = self.submit_change(key, date.map(Day::iso), cx)?;
        if let Some(Input { date: Some(picker), pending, .. }) = self.controls.inputs.fields.get_mut(key) {
            picker.submitted = Some((serial, date));
            *pending = Some(serial);
        }
        Some(serial)
    }

    pub(super) fn commit_date(&mut self, key: &str, cx: &mut Cx<Self>) -> Result<Option<u64>, ()> {
        let Some(input) = self.controls.inputs.fields.get(key) else { return Ok(None) };
        if input.child.composing(cx) {
            return Err(());
        }
        if input.pending != Some(u64::MAX) {
            return Ok(input.pending);
        }
        let Some(picker) = &input.date else { return Ok(None) };
        if picker.confirm {
            return Ok(None);
        }
        let serial = self.send_date(key, picker.month.selected, cx).ok_or(())?;
        Ok(Some(serial))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_snapshot_still_restores_the_month_and_focus() {
        let source = serde_json::json!({"cursor":"2028-02-29","month_focus":true});
        let date: SavedDate = serde_json::from_value(source.clone()).unwrap();
        assert!(date.accepted.is_none() && !date.unconfirmed);
        assert_eq!(serde_json::to_value(date).unwrap(), source);
    }

    #[test]
    fn ambiguous_spelling_only_survives_while_it_means_the_accepted_day() {
        let node = description(Some("2028-02-29"));
        let mut picker = Picker::new(&node);
        picker.update(&node, 1);
        let leap = Some(Day::new(2028, 2, 29));
        picker.recheck("29 Feb", leap, false);
        assert_eq!(picker.accepted(), leap);
        picker.month.today = Day::new(2029, 1, 1);
        picker.recheck("29 Feb", leap, false);
        assert!(!picker.draft && picker.problem.is_none());
        assert_eq!(picker.month.selected, leap);
        picker.recheck("2028-02-29", leap, false);
        assert!(picker.draft);
    }

    fn description(value: Option<&str>) -> Node {
        let mut node = Node { kind: "DatePicker".into(), key: "done".into(), ..Default::default() };
        for (key, text) in [("earliest", "2028-01-20"), ("latest", "2028-03-10"), ("today", "2028-03-09"), ("name", "Done on")] {
            node.props.insert(key.into(), text.into());
        }
        node.props.insert("value".into(), value.into());
        node.props.insert("marks".into(), serde_json::json!(["2028-01-15", "2028-02-29"]));
        node.callbacks.insert("change".into(), 1);
        node
    }

    #[test]
    fn a_blank_date_and_a_mistake_both_clear_the_value() {
        let node = description(None);
        let mut date = Picker::new(&node);
        date.update(&node, 1);
        for (entry, error) in [("2028-01-19", Some(Problem::Early)), ("2028-03-11", Some(Problem::Late)), ("31 Feb", Some(Problem::Invalid)), ("", None)] {
            assert_eq!(date.read(entry), None);
            assert!(date.problem == error, "{entry}");
            assert_eq!(date.explanation().is_some(), error.is_some());
        }
        for (entry, month, day) in [("20 Jan", 1, 20), ("29 Feb", 2, 29), ("2028-03-10", 3, 10)] {
            assert_eq!(date.read(entry), Some(Day::new(2028, month, day)));
            assert_eq!(date.explanation(), None);
        }
    }

    #[test]
    fn a_reply_after_new_year_keeps_the_day_that_was_typed() {
        let leap = Some(Day::new(2028, 2, 29));
        for (serial, value) in [(3, None), (4, Some("2028-02-29"))] {
            let mut date = Picker::new(&description(None));
            date.draft = true;
            date.month.selected = date.read("29 Feb");
            assert_eq!(date.month.selected, leap);
            date.submitted = Some((4, leap));
            let accepted = date.accepted();
            let mut node = description(value);
            node.props.insert("today".into(), "2029-01-01".into());
            date.update(&node, serial);
            date.recheck("29 Feb", accepted, false);
            assert_eq!(date.month.selected, leap);
            assert!(!date.draft && !date.needs_correction());
        }
    }

    #[test]
    fn a_late_reply_leaves_the_newer_draft_and_cursor_alone() {
        let before = description(Some("2028-01-20"));
        let mut date = Picker::new(&before);
        date.update(&before, 1);
        let cursor = Day::new(2028, 3, 3);
        let leap_day = Day::new(2028, 2, 29);
        date.month.cursor = cursor;
        date.month.selected = Some(leap_day);
        date.draft = true;
        date.submitted = Some((4, Some(leap_day)));
        let marks = date.month.marks.clone();
        for (serial, reply) in [(3, None), (4, Some("2028-02-29"))] {
            date.update(&description(reply), serial);
            assert_eq!(date.current(), Some(leap_day));
            assert_eq!(date.month.cursor, cursor);
            assert_eq!(date.month.selected, Some(leap_day));
            assert!(date.draft);
            assert!(Rc::ptr_eq(&date.month.marks, &marks));
        }
        date.update(&before, 5);
        assert!(!date.draft);
        assert_eq!(date.month.selected, Some(Day::new(2028, 1, 20)));
        assert_eq!(date.month.cursor, Day::new(2028, 1, 20));
    }
}

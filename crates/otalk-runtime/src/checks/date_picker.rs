//! A check keeps the spelling of an unfinished date and the calendar
//! cursor for each field. Only a pick or a text edit changes the app.

use super::{FocusTarget, InputAction, InputFocus, Node, Res, View};
use crate::time;

pub(super) struct DateEntry {
    value: Option<i32>,
    cursor: i32,
    spelling: String,
    pub(super) present: bool,
}

fn day(node: &Node, name: &str) -> Option<i32> {
    time::read_date(node.props.get(name)?.as_str()?)
}

fn clamp(node: &Node, cursor: i32) -> i32 {
    let first = day(node, "earliest").unwrap_or(cursor);
    let last = day(node, "latest").unwrap_or(cursor);
    cursor.max(first).min(last)
}

impl DateEntry {
    fn new(node: &Node) -> Self {
        let value = day(node, "value");
        let cursor = clamp(node, value.or_else(|| day(node, "today")).unwrap_or_default());
        Self { value, cursor, spelling: String::new(), present: false }
    }

    pub(super) fn invalid(&self) -> Option<&str> {
        (self.value.is_none() && !self.spelling.is_empty()).then_some(&self.spelling)
    }

    pub(super) fn into_invalid(self) -> Option<(String, String)> {
        self.invalid()?;
        Some((self.spelling, time::iso_date(self.cursor)))
    }

    fn update(&mut self, node: &Node) {
        if day(node, "value") != self.value {
            *self = Self::new(node);
        } else {
            self.cursor = clamp(node, self.cursor);
            // After New Year, a short date may mean a different day.
            if self.value.is_some() && !self.spelling.is_empty() && node.date_input(&self.spelling).ok() != Some(self.value) {
                self.spelling.clear();
            }
        }
        self.present = true;
    }

    fn commit(&mut self, node: &Node, value: Option<i32>, text: String) -> InputAction {
        if let Some(day) = value {
            self.cursor = day;
        }
        let iso = value.map(time::iso_date);
        self.spelling = if iso.as_deref() == Some(text.as_str()) { String::new() } else { text };
        self.value = value;
        if day(node, "value") == value {
            return InputAction::default();
        }
        InputAction::invoke(node.callbacks["change"], vec![iso.into()])
    }
}

impl InputFocus {
    // A check reads the accepted ISO value. Typing continues in the
    // original spelling, so “28 Feb” can still take a year.
    pub(super) fn entry_text<'a>(&'a self, node: &'a Node) -> &'a str {
        if node.kind == "DatePicker"
            && let Some(entry) = self.dates.get(&node.field_key())
            && !entry.spelling.is_empty()
        {
            return &entry.spelling;
        }
        node.text()
    }

    pub(super) fn sync_date(&mut self, node: &Node) {
        if !self.dates.is_empty()
            && let Some(entry) = self.dates.get_mut(&node.field_key())
            && !entry.present
        {
            entry.update(node);
        }
    }

    pub(super) fn retain_dates(&mut self) {
        self.dates.retain(|_, entry| std::mem::take(&mut entry.present) || entry.invalid().is_some());
    }

    pub(super) fn edit_date(&mut self, node: &Node, text: String) -> Res<InputAction> {
        let value = node.date_input(&text)?;
        let entry = self.dates.entry(node.field_key()).or_insert_with(|| DateEntry::new(node));
        Ok(entry.commit(node, value, text))
    }
}

impl View {
    pub(super) fn date_key(&self, focus: &mut InputFocus, command: &str, modifiers: &[&str]) -> Option<(InputAction, &Node)> {
        let FocusTarget::Date { key, month } = focus.target.as_mut()? else { return None };
        let enter = matches!(command, "Down" | "down") && matches!(modifiers, [m] if m.eq_ignore_ascii_case("alt"));
        if !enter && (!modifiers.is_empty() || !*month && command != "Enter") {
            return None;
        }
        let node = self.inputs().find(|(n, _)| n.kind == "DatePicker" && n.matches_field(key) && n.callbacks.contains_key("change"))?.0;
        let entry = focus.dates.entry(key.clone()).or_insert_with(|| DateEntry::new(node));
        let action = if enter {
            *month = true;
            InputAction::default()
        } else if !*month {
            // A new limit can admit text that the app still sees as empty.
            // Enter confirms that date before it can submit the form.
            let date = node.date_input(entry.invalid()?).ok()??;
            entry.commit(node, Some(date), String::new())
        } else {
            let cursor = entry.cursor;
            let next = match command {
                "Escape" => {
                    *month = false;
                    return Some((InputAction::default(), node));
                }
                "Enter" | "Space" => {
                    *month = false;
                    return Some((entry.commit(node, Some(cursor), String::new()), node));
                }
                "Left" | "left" => cursor - 1,
                "Right" | "right" => cursor + 1,
                "Up" | "up" => cursor - 7,
                "Down" | "down" => cursor + 7,
                "PageUp" => time::plus(cursor, 0, -1, 0),
                "PageDown" => time::plus(cursor, 0, 1, 0),
                // Checks have no region. Match the Monday-first weekday numbers in OTalk.
                "Home" => cursor + 1 - time::weekday(cursor) as i32,
                "End" => cursor + 7 - time::weekday(cursor) as i32,
                _ => return None,
            };
            entry.cursor = clamp(node, next);
            InputAction::default()
        };
        Some((action, node))
    }
}

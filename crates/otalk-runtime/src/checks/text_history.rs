//! Undo and Redo in checks and previews replay the whole text through
//! the field's current callback. Keep a step only if the app accepted it.

use super::{FieldKey, InputAction, J, Node, View};
use std::collections::VecDeque;

const BYTES: usize = 64 * 1024;
const FIELDS: usize = 4;
const STEPS: usize = 16;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Field,
    ManyLines,
    Editor,
}

fn kind(node: &Node) -> Option<Kind> {
    // A custom reading can differ from the text the user edited.
    if node.unavailable() || node.props.contains_key("value") || !node.callbacks.contains_key("change") {
        return None;
    }
    match node.kind.as_str() {
        "Field" if node.multiline() => Some(Kind::ManyLines),
        "Field" => Some(Kind::Field),
        "Editor" => Some(Kind::Editor),
        _ => None,
    }
}

struct Field {
    key: FieldKey,
    kind: Kind,
    values: VecDeque<Box<str>>,
    at: usize,
    present: bool,
}

impl Field {
    fn matches(&self, node: &Node) -> bool {
        node.matches_field(&self.key) && kind(node) == Some(self.kind) && node.text() == self.values[self.at].as_ref()
    }

    fn bytes(&self) -> usize {
        self.values.iter().map(|s| s.len()).sum()
    }
}

#[derive(Default)]
pub(super) struct History(VecDeque<Field>);

impl History {
    pub(super) fn update(&mut self, view: &View) {
        if self.0.is_empty() {
            return;
        }
        for (node, display) in view.inputs() {
            if display.is_none()
                && let Some(field) = self.0.iter_mut().find(|field| field.matches(node))
            {
                field.present = true;
            }
        }
        self.0.retain_mut(|field| std::mem::take(&mut field.present));
    }

    pub(super) fn record(&mut self, node: &Node, next: &str) {
        let Some(kind) = kind(node) else { return };
        let prior = node.text();
        if prior == next {
            return;
        }
        let previous = self.0.iter().position(|f| node.key == f.key.0).and_then(|i| self.0.remove(i));
        // A replacement too large to undo also breaks the old chain.
        if prior.len() + next.len() > BYTES {
            return;
        }
        let mut field = previous.filter(|f| f.matches(node)).unwrap_or_else(|| Field { key: node.field_key(), kind, values: VecDeque::from([Box::from(prior)]), at: 0, present: false });
        field.values.truncate(field.at + 1);
        field.values.push_back(next.into());
        while field.values.len() > STEPS + 1 || field.bytes() > BYTES {
            field.values.pop_front();
        }
        field.at = field.values.len() - 1;
        while self.0.len() >= FIELDS || field.bytes() + self.0.iter().map(Field::bytes).sum::<usize>() > BYTES {
            self.0.pop_front();
        }
        self.0.push_back(field);
    }

    pub(super) fn shortcut(&mut self, node: &Node, event: &str) -> Option<InputAction> {
        let field = self.0.iter_mut().find(|field| field.matches(node))?;
        let at = field.at.checked_add_signed(if event == "undo" { -1 } else { 1 })?;
        let text = field.values.get(at)?;
        field.at = at;
        Some(InputAction::invoke(node.callbacks["change"], vec![J::from(text.as_ref())]))
    }
}

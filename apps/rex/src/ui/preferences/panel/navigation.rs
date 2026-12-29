//! Search a single evaluated book. A live edit or language change
//! replaces its index and every saved result in one step.

use super::*;
use olo_kit::words;
use std::collections::VecDeque;

struct Terms {
    label: String,
    page: String,
    extra: String,
}

fn normalized(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ").to_lowercase()
}

impl Terms {
    fn new(layout: &Layout, row: usize) -> Self {
        let item = layout.item(row);
        let section = layout.section(row);
        let label = normalized(&of_text(&item.label));
        let page = normalized(&format!("{} {}", of_text(&section.category), of_text(&section.title)));
        // Include the English names and the public setting path as well
        // as the descriptions from the localized workspace.
        let extra = normalized(&[item.id.as_str(), &item.label, &section.title, &section.category, &of_text(&item.keywords), &of_text(&item.detail)].join(" "));
        Self { label, page, extra }
    }

    fn rank(&self, phrase: &str, words: &[&str]) -> Option<u8> {
        if self.label == phrase {
            return Some(0);
        }
        if self.label.starts_with(phrase) {
            return Some(1);
        }
        if self.label.contains(phrase) {
            return Some(2);
        }
        if words.iter().all(|word| self.label.contains(*word)) {
            return Some(3);
        }
        if words.iter().all(|word| self.label.contains(*word) || self.page.contains(*word)) {
            return Some(4);
        }
        words.iter().all(|word| self.label.contains(*word) || self.page.contains(*word) || self.extra.contains(*word)).then_some(5)
    }
}

pub(super) struct Index {
    language: &'static str,
    terms: Vec<Terms>,
    results: VecDeque<(Option<usize>, String, Vec<usize>)>,
}

impl Index {
    pub(super) fn new(layout: &Layout) -> Self {
        let terms = (0..layout.entries.len()).map(|i| Terms::new(layout, i)).collect();
        Self { language: words::current().code, terms, results: VecDeque::new() }
    }

    pub(super) fn stale(&self) -> bool {
        self.language != words::current().code
    }

    pub(super) fn matches(&mut self, layout: &Layout, section: Option<usize>, query: &str) -> Vec<usize> {
        let query = query.trim();
        let in_scope = |i: usize| section.is_none_or(|s| layout.entries[i].section == s);
        if query.is_empty() {
            return (0..self.terms.len()).filter(|&i| in_scope(i)).collect();
        }
        // Full IDs disambiguate names such as .shader and .shaders.
        if let Some(index) = layout.position(&query.to_ascii_lowercase()) {
            return in_scope(index).then_some(index).into_iter().collect();
        }
        let phrase = normalized(query);
        if phrase.is_empty() {
            return Vec::new();
        }
        if let Some((_, _, rows)) = self.results.iter().find(|(s, q, _)| *s == section && *q == phrase) {
            return rows.clone();
        }
        let words = phrase.split_whitespace().collect::<Vec<_>>();
        let mut scored = self.terms.iter().enumerate().filter(|(i, _)| in_scope(*i)).filter_map(|(i, t)| t.rank(&phrase, &words).map(|score| (score, i))).collect::<Vec<_>>();
        scored.sort_unstable();
        let rows = scored.into_iter().map(|(_, i)| i).collect::<Vec<_>>();
        self.results.truncate(7);
        self.results.push_front((section, phrase, rows.clone()));
        rows
    }
}

/// A visit only remembers stable IDs and a bounded query, never an
/// editor draft or the value a user has set.
#[derive(PartialEq)]
struct Visit {
    section: Option<String>,
    query: String,
    selected: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct History {
    back: VecDeque<Visit>,
    forward: VecDeque<Visit>,
}

impl Panel {
    fn place(&self, cx: &Cx<Self>) -> Visit {
        Visit {
            section: self.section.map(|i| self.layout.source.sections[i].id.clone()),
            query: self.search.read(cx).text().to_owned(),
            selected: self.selected.map(|i| self.layout.entries[i].setting.id),
        }
    }

    pub(super) fn visit(&mut self, section: Option<usize>, focus: Option<usize>, cx: &mut Cx<Self>) {
        let before = self.place(cx);
        self.section = section;
        self.search.update(cx, |field, cx| field.set_text(String::new(), cx));
        self.filter(focus, cx);
        if before != self.place(cx) {
            self.history.forward.clear();
            self.history.back.truncate(31);
            self.history.back.push_front(before);
        }
        if focus.is_some() {
            self.list.focus(cx);
        } else {
            self.search.focus(cx);
        }
    }

    pub(super) fn step(&mut self, back: bool, cx: &mut Cx<Self>) {
        let current = self.place(cx);
        let history = &mut self.history;
        let (from, to) = if back { (&mut history.back, &mut history.forward) } else { (&mut history.forward, &mut history.back) };
        let Some(next) = from.pop_front() else { return };
        to.push_front(current);
        self.section = self.layout.source.sections.iter().position(|s| Some(&s.id) == next.section.as_ref());
        let focus = next.selected.and_then(|id| self.layout.position(id));
        self.search.update(cx, |f, cx| f.set_text(next.query, cx));
        self.filter(focus, cx);
        if self.rows.is_empty() || !self.search.read(cx).text().is_empty() {
            self.search.focus(cx);
        } else {
            self.list.focus(cx);
        }
    }

    pub(super) fn toolbar(&self, cx: &mut Cx<Self>) -> Element {
        let mut pages = vec!["All".into()];
        let mut headings = Vec::new();
        let mut previous = "";
        for s in &self.layout.source.sections {
            if !s.category.is_empty() && s.category != previous {
                headings.push((pages.len(), of_text(&s.category)));
            }
            previous = &s.category;
            pages.push(of_text(&s.title));
        }
        let layout = self.layout.clone();
        let menu = MenuField::new("preferences-section", pages, self.section.map_or(0, |i| i + 1)).name("Section").headings(headings).opens_below().on_change(cx.listener(
            move |v: &mut Self, index: &usize, cx| {
                if Arc::ptr_eq(&layout, &v.layout) && *index <= layout.source.sections.len() {
                    v.visit(index.checked_sub(1), None, cx);
                }
            },
        ));
        let back = widgets::ArrowButton::back("Back").enabled(!self.history.back.is_empty()).on_click(cx.listener(|v: &mut Self, _, cx| v.step(true, cx)));
        let forward = widgets::ArrowButton::on("Forward").enabled(!self.history.forward.is_empty()).on_click(cx.listener(|v: &mut Self, _, cx| v.step(false, cx)));
        div().flex().flex_shrink_0().items_center().gap(px(m::TIGHT)).child(back).child(forward).child(menu).child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.search)))
    }

    pub(super) fn navigation_key(&mut self, e: &olo_kit::KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        let m = &k.modifiers;
        if self.search.read(cx).is_composing() || self.field.read(cx).is_composing() {
            return;
        }
        let searching = self.search.is_focused(cx);
        if k.key == "enter" && !m.modified() && (searching || self.list.is_focused(cx)) {
            // Keep a held Return from opening a result or changing its value.
            if e.is_held {
                cx.capture_press(e);
            }
        } else if searching && !m.modified() && matches!(k.key.as_str(), "up" | "down") {
            cx.stop_propagation();
            if let Some(at) = self.list.selected_row()
                && at < self.rows.len()
            {
                let row = if k.key == "up" { at.saturating_sub(1) } else { (at + 1).min(self.rows.len() - 1) };
                self.list.select_row(row);
                self.select(cx);
            }
        } else if m.alt && !m.shift && !m.control && !m.platform && !searching && !self.field.is_focused(cx) && matches!(k.key.as_str(), "left" | "right") {
            cx.capture_press(e);
            if !e.is_held {
                self.step(k.key == "left", cx);
            }
        } else if !m.modified() && k.key == "escape" && (searching || self.list.is_focused(cx)) && !self.search.read(cx).text().is_empty() {
            cx.capture_press(e);
            if !e.is_held {
                self.visit(self.section, self.selected, cx);
                self.search.focus(cx);
            }
        } else if !m.alt && !m.shift && (m.control || m.platform) && k.key == "f" {
            cx.capture_press(e);
            self.search.focus(cx);
        }
    }
}

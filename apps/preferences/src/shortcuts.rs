//! Keyboard ▸ Shortcuts: every shortcut of the keyboard profile:
//! app_server's (tiling, workspaces, Twitcher, Find, screenshots, …),
//! then every app's (Copy, Close, …) and each app's own (Tracker's Move to
//! Trash), as the profile's platform writes keys. Press Return on a shortcut,
//! then type new ones: app_server records them (only it can tell ⌘ from
//! Ctrl) and they replace the old, taken from any other shortcut that
//! had them. Any change makes a platform's profile "… (Customized)".
//!
//! A shortcut can be two chords in turn (`olo_protocol::Keys`: the first
//! begins a group, the second picks from it): Add a Second Key, for the
//! shortcut just given a chord, records the second. It is asked for, not
//! waited for after every chord: the next key typed after giving a
//! shortcut its keys is as likely that shortcut being tried.
//!
//! Search matches each row by its title, group and displayed keys.
//! Excluding a word hides the row even when the group matches. A
//! heading stays visible while at least one shortcut matches.

mod commands;

use std::rc::Rc;

use olo_kit::{
    Bounds, Child, Cx, FontWeight, Painter, ParentElement as _, Pixels, Styled as _, div, metrics as m,
    palette::Palette,
    point, px,
    search::{Query, SearchEvent, SearchField, search_field},
    size,
    style::{self, c},
    theme,
    widgets::{Button, Column, ColumnListView, ListModel, StringView, TextField},
};
use olo_protocol::{
    Chord, Keys, Settings, app_keys,
    shortcuts::{self, Entry, GROUPS, SHORTCUTS},
};

use crate::{PanelView, form::Ui, keyboard, server::Server};

pub struct State {
    commands: commands::Commands,
    /// The shortcut being recorded (its id).
    recording: Option<&'static str>,
    /// The chord the shortcut being recorded has: what's recorded now is
    /// its second (Add a Second Key).
    first: Option<Chord>,
    /// The shortcut last given one chord here, and the chord: the one
    /// Add a Second Key adds to.
    last: Option<(&'static str, Chord)>,
    /// What the last change did, to say under the list.
    /// What the last change took from another shortcut, said under the
    /// list, and the shortcuts as that change left them: said only while
    /// they stand so (after Revert or Defaults it was still said, of keys
    /// that had gone back: QA 005).
    /// (And whether the panel has been drawn with them yet: the change
    /// is on its way to the settings the panel draws from as it is made.)
    note: Option<(String, olo_protocol::shortcuts::KeyboardProfile, bool)>,
    /// The name being typed for the profile's Save As.
    pub saving: Option<Child<TextField>>,
    list: ListModel,
    rows: Rc<Vec<Row>>,
    /// The search field above the list.
    search: Child<SearchField>,
    /// The text in the search field. Each `SearchEvent::Changed` sets
    /// this value again.
    searched: String,
    /// The rows that show (indices into `rows`).
    shown: Rc<Vec<usize>>,
    /// The search text and the profile that `shown` agrees with. When one
    /// of them changes, the panel finds the rows again. The panel examines
    /// the keys as the profile writes them.
    shown_for: Option<(String, olo_protocol::shortcuts::KeyboardProfile)>,
}

impl State {
    /// A shortcut's keys are being typed: nothing else of the panel's
    /// is to be pressed meanwhile (Defaults, Revert).
    pub fn recording(&self) -> bool {
        self.recording.is_some() || self.commands.editor.is_some()
    }

    pub fn leave_tab(&mut self, server: &Server) {
        if self.recording.take().is_some() || self.commands.recording() {
            server.record_shortcut(false);
            self.commands.stop_recording();
            self.first = None;
        }
    }

    pub fn received(&mut self, answer: Result<Vec<shortcuts::CommandShortcut>, String>, cx: &mut Cx<PanelView>) {
        self.commands.busy = false;
        self.commands.loaded = true;
        match answer {
            Ok(commands) => {
                let mut all = Vec::new();
                if !commands.is_empty() {
                    all.push(Row::Group("Commands"));
                    for (i, row) in commands.iter().enumerate() {
                        all.push(Row::Command(i, row.name.clone(), row.keys.iter().filter_map(|key| key.parse().ok()).collect()));
                    }
                }
                all.extend(rows());
                self.list.state_mut().selected.clear();
                self.rows = Rc::new(all);
                self.commands.rows = commands;
                self.commands.editor = None;
                self.commands.error = None;
                self.shown_for = None;
                self.list.scroll().set_offset(cx, point(px(0.0), px(0.0)));
            }
            Err(message) => self.commands.error = Some(message),
        }
        cx.notify();
    }

    // A new search can hide the row. A profile change can also replace
    // its first key before the second click reaches us.
    fn second_target(&self, s: &Settings) -> Option<(&'static str, Chord)> {
        let (id, first) = self.last?;
        let (text, profile) = self.shown_for.as_ref()?;
        if self.recording.is_some() || text != &self.searched || profile != &s.keyboard.profile {
            return None;
        }
        let row = *self.shown.get(self.list.selected_row()?)?;
        match &self.rows[row] {
            Row::Shortcut(e) if e.id == id && e.keys(profile) == [Keys::from(first)] => Some((id, first)),
            _ => None,
        }
    }

    pub fn new(cx: &mut Cx<PanelView>) -> State {
        let search = search_field(cx, "Find a command or key…");
        cx.subscribe(&search, |v: &mut PanelView, e: &SearchEvent, cx| {
            if let SearchEvent::Changed = e
                && let Some(st) = keyboard::state_of(v).map(|k| &mut k.shortcuts)
            {
                st.searched = st.search.read(cx).text(cx).to_owned();
                // Show the results from the top of the list.
                st.list.scroll().set_offset(cx, point(px(0.0), px(0.0)));
                cx.notify();
            }
        });
        State {
            commands: commands::Commands::default(),
            recording: None,
            first: None,
            last: None,
            note: None,
            saving: None,
            list: ListModel::new(false),
            rows: Rc::new(rows()),
            search,
            searched: String::new(),
            shown: Rc::default(),
            shown_for: None,
        }
    }
}

enum Row {
    Group(&'static str),
    Shortcut(Entry),
    Command(usize, String, Vec<Keys>),
}

fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for g in GROUPS {
        rows.push(Row::Group(g));
        rows.extend(SHORTCUTS.iter().filter(|i| i.group == *g).filter_map(|i| shortcuts::entry(i.id)).map(Row::Shortcut));
    }
    let apps = std::iter::once(None).chain(app_keys::APPS.iter().map(|(a, _)| Some(*a)));
    for app in apps {
        let keys: Vec<Entry> = shortcuts::entries().filter(|e| e.scope == Some(app)).collect();
        if !keys.is_empty() {
            rows.push(Row::Group(app_keys::app_title(app)));
            rows.extend(keys.into_iter().map(Row::Shortcut));
        }
    }
    rows
}

/// Returns the rows that agree with `text` (indices into `rows`). The
/// keys are written as the profile in `s` writes them. If `text` has no
/// words, the function returns all the rows.
fn found(rows: &[Row], text: &str, s: &Settings) -> Vec<usize> {
    let query = Query::parse(text, &[]);
    if query.is_empty() {
        return (0..rows.len()).collect();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let Row::Group(name) = &rows[i] else {
            i += 1;
            continue;
        };
        let group = olo_kit::words::tr(name);
        let end = rows[i + 1..].iter().position(|r| matches!(r, Row::Group(_))).map_or(rows.len(), |n| i + 1 + n);
        let hits: Vec<usize> = (i + 1..end)
            .filter(|&j| match &rows[j] {
                Row::Shortcut(e) => query.words_in(&[olo_kit::words::tr(e.title), e.title, group, name, &keys_text(e, s)]),
                Row::Command(_, title, keys) => query.words_in(&[title, group, name, &Keys::labels(keys, s.keyboard.profile.platform)]),
                Row::Group(_) => false,
            })
            .collect();
        if !hits.is_empty() {
            out.push(i);
            out.extend(hits);
        }
        i = end;
    }
    out
}

/// The keys' place in the row whose keys are being typed: a field waiting
/// for them, as a text field with the keyboard is (its white in the
/// keyboard's ring, the caret drawn as the kit draws one), at the row's
/// right where the keys go. `words` is the first chord, typed (the caret
/// after it, for the second), or what to do, in a hint's grey with the
/// caret at its start as an empty field's. (A row being recorded looked
/// like any chosen row: the looks at Keyboard, 2026-11-20, "a well, a
/// caret".)
fn waiting_field(g: &mut Painter, row: Bounds<Pixels>, words: &str, typed: bool, p: &Palette) {
    let font = style::ui_font(FontWeight::NORMAL);
    let w = f32::from(style::text_width(words.to_owned(), style::PLAIN_SIZE, font.clone())).ceil();
    let width = (w + 2.0 * m::TEXT_INSET + 2.0 * CARET_ROOM).max(KEYS_FIELD).min(f32::from(row.size.width) - FIELD_END);
    let words = style::fit(g, words.to_owned().into(), style::PLAIN_SIZE, &font, px((width - 2.0 * m::TEXT_INSET - 2.0 * CARET_ROOM).max(0.0)));
    // (A list's row is 20 points: a field's two-line sunken bevel in it
    // left a line of text no room for its descenders, so the field is a
    // text field's white and the keyboard's ring, one line, the row's
    // height (a point in from the row, the descenders touched the ring:
    // both looks, 2026-11-29), its right edge the keys column's.)
    let field = style::snap(g, Bounds { origin: point(row.right() - px(FIELD_END + width), row.top()), size: size(px(width), row.size.height) });
    style::fill_rect(g, field, c(p.document_background));
    style::frame_rect(g, field, c(p.keyboard_navigation));
    let (x, y) = (style::snap_coord(g, field.left() + px(m::TEXT_INSET)), row.center().y);
    let caret_at = if typed {
        let drawn = style::label(g, x, y, style::Align::Left, words.clone(), style::PLAIN_SIZE, font, c(p.document_text));
        drawn.right() + px(CARET_ROOM)
    } else {
        // (Clear of the caret before it: at the caret, its "T" touched
        // it.)
        style::label(g, x + px(CARET_ROOM), y, style::Align::Left, words.clone(), style::PLAIN_SIZE, font, style::disabled_text(p));
        x
    };
    // (As tall as the words' capitals and descenders, in from the ring.)
    let tall = CARET.min(f32::from(field.size.height) - 6.0);
    let caret = Bounds { origin: point(style::snap_coord(g, caret_at), style::snap_coord(g, y - px(tall / 2.0))), size: size(style::hairline(g), px(tall)) };
    style::fill_rect(g, caret, c(p.navigation_base));
}

/// The caret's height in the field.
const CARET: f32 = 13.0;

/// The field a shortcut's keys are typed into: as wide as its words, this
/// at least (a chord of four keys and a second), its right edge where the
/// keys column ends (as far in from the row's as the keys are: at 4 it
/// stood 4 points past them, near the scroll bar: both looks,
/// 2026-11-29), and the room between its caret and its words.
const KEYS_FIELD: f32 = 112.0;
const FIELD_END: f32 = 8.0;
const CARET_ROOM: f32 = 3.0;

/// How a shortcut's keys read: "⇧⌘←", several with a comma between
/// (two chords in turn have room between: "⌃⌥⌘Z  V"), or "None".
fn keys_text(e: &Entry, s: &Settings) -> String {
    let p = &s.keyboard.profile;
    let keys = e.keys(p);
    if keys.is_empty() { olo_kit::words::tr("None").to_owned() } else { olo_protocol::Keys::labels(&keys, p.platform) }
}

pub fn ui(ui: &mut Ui, server: &Server, st: &mut State) {
    if !st.commands.loaded && !cfg!(test) {
        st.commands.request(ui.cx, None);
    }
    if st.commands.editor.is_some() {
        commands::editor(ui, server, &mut st.commands);
        return;
    }
    // The keys typed while recording (or that it ended).
    if let Some(id) = st.recording
        && let Some(recorded) = server.take_recorded()
    {
        st.recording = None;
        let first = st.first.take();
        // What it's given: the chord typed; with a first chord, that and
        // the one typed, in turn. (Esc, or no key, for a second: it
        // keeps the one it has.)
        let typed = recorded.map(|keys| if keys.is_empty() { None } else { keys.parse::<Chord>().ok() });
        let given = match (first, typed) {
            (_, None) | (Some(_), Some(None)) => None,
            (None, Some(chord)) => Some(chord.map(Keys::from)),
            (Some(first), Some(Some(then))) => Some(Some(Keys { first, then: Some(then) })),
        };
        st.last = None;
        st.note = given.and_then(|keys| {
            if let Some(key) = keys
                && let Some(row) = st.commands.rows.iter().find(|c| c.keys.iter().filter_map(|k| k.parse::<Keys>().ok()).any(|k| k.clashes(&key)))
            {
                return Some((olo_kit::tr!("“{}” already uses these keys. Choose other keys.", row.name), ui.s.keyboard.profile.clone(), true));
            }
            let mut keyboard = ui.s.keyboard.clone();
            let taken = shortcuts::assign(&mut keyboard.profile, id, keys);
            keyboard.profile_changed();
            let platform = keyboard.profile.platform;
            let after = keyboard.profile.clone();
            crate::prefs().edit_as("", "Shortcut", |s| s.keyboard = keyboard);
            st.last = keys.and_then(|k| k.single()).map(|c| (id, c));
            let taken: Vec<&str> = taken.into_iter().map(olo_kit::words::tr).collect();
            (!taken.is_empty()).then(|| (olo_kit::tr!("{} was taken from “{}”.", keys.map(|c| c.label(platform)).unwrap_or_default(), taken.join("”, “")).to_string(), after, false))
        });
    }

    ui.settings_section("Keyboard Profile", |ui| keyboard::profile(ui, st.saving.as_ref()));
    let s = ui.s.clone();
    if st.shown_for.as_ref().is_none_or(|(text, profile)| *text != st.searched || *profile != s.keyboard.profile) {
        let selected = st.list.selected_row().and_then(|i| st.shown.get(i)).copied();
        st.shown = Rc::new(found(&st.rows, &st.searched, &s));
        let selected = selected.and_then(|old| st.shown.iter().position(|i| *i == old)).or_else(|| st.shown.iter().position(|i| !matches!(st.rows[*i], Row::Group(_))));
        st.list.state_mut().selected.clear();
        if let Some(index) = selected {
            st.list.select_row(index);
        }
        st.shown_for = Some((st.searched.clone(), s.keyboard.profile.clone()));
    }
    let rows = st.rows.clone();
    let shown = st.shown.clone();
    let has_own = !s.keyboard.profile.shortcuts.is_empty();
    let recording = st.recording;
    let has_first = st.first;
    let n = shown.len();
    let server2 = server.clone();
    let open = ui.on_view(move |v, i: &usize, cx| {
        let Some(st) = keyboard::state_of(v).map(|k| &mut k.shortcuts) else { return };
        let row = st.shown.get(*i).and_then(|r| st.rows.get(*r));
        if let Some(Row::Command(index, ..)) = row {
            if st.recording.is_none() && !st.commands.busy {
                st.commands.open(Some(*index), cx);
            }
            return;
        }
        let Some(Row::Shortcut(info)) = row else { return };
        let id = info.id;
        st.first = None;
        if st.recording == Some(id) {
            st.recording = None;
            server2.record_shortcut(false);
        } else {
            st.recording = Some(id);
            st.note = None;
            st.last = None;
            server2.take_recorded();
            server2.record_shortcut(true);
        }
        cx.notify();
    });
    // Add a Second Key: the shortcut last given a chord records another,
    // to be pressed after it.
    let server3 = server.clone();
    let second = ui.on_click_view(move |v, cx| {
        let Some(st) = keyboard::state_of(v).map(|k| &mut k.shortcuts) else { return };
        let Some((id, chord)) = crate::prefs().settings.as_ref().and_then(|s| st.second_target(s)) else { return };
        (st.recording, st.first, st.note) = (Some(id), Some(chord), None);
        server3.take_recorded();
        server3.record_shortcut(true);
        cx.notify();
    });
    let platform = s.keyboard.profile.platform;
    let columns = [Column::new("Command", 240.0).no_sort(), Column::new("Keys", 146.0).no_sort(), Column::new("Second key", 106.0).no_sort()];
    let list = ColumnListView::new(ui.cx, "keyboard-shortcuts", &st.list, columns, n, move |_: &PanelView, cell, g| {
        let row = &rows[shown[cell.row]];
        let p = theme::palette();
        if let Row::Group(name) = row {
            if cell.column == 0 {
                cell.text_with(g, olo_kit::words::tr(name), style::ui_font(FontWeight::BOLD), cell.text_color);
            }
            return;
        }
        if cell.column == 0 {
            match row {
                Row::Shortcut(info) => cell.text(g, olo_kit::words::tr(info.title)),
                Row::Command(_, title, _) => cell.text(g, title.clone()),
                Row::Group(_) => {}
            }
            return;
        }
        if matches!(row, Row::Shortcut(info) if recording == Some(info.id)) {
            if cell.column == 1 {
                let text = has_first.map(|chord| format!("{}  …", chord.label(platform))).unwrap_or_else(|| olo_kit::words::tr("Type the keys…").to_owned());
                cell.say(text.clone());
                waiting_field(g, cell.bounds, &text, has_first.is_some(), &p);
            }
            return;
        }
        let assigned;
        let keys = match row {
            Row::Command(_, _, keys) => keys.as_slice(),
            Row::Shortcut(info) => {
                assigned = info.keys(&s.keyboard.profile);
                assigned.as_slice()
            }
            Row::Group(_) => return,
        };
        // Alternatives stay together. Only a single sequence can be
        // split across columns without losing which strokes go together.
        let text = match (keys, cell.column) {
            ([key], 1) => key.first.label(platform),
            ([key], _) => key.then.map(|c| c.label(platform)).unwrap_or_default(),
            ([], 1) => olo_kit::words::tr("None").to_owned(),
            (_, 1) => Keys::labels(keys, platform),
            _ => return,
        };
        if text.is_empty() {
            return;
        }
        let width = style::key_combo_width(&text);
        if keys.is_empty() || width + 2.0 * m::CELL_INSET > f32::from(cell.bounds.size.width) {
            cell.text(g, text);
        } else {
            let right = cell.bounds.left() + px(m::CELL_INSET + width);
            style::key_combo(g, point(right, cell.bounds.center().y), &text, cell.text_color);
            cell.say(text);
        }
    })
    .empty_text("Nothing matches.")
    .on_open(open)
    .on_select(ui.on_view(|v, _, cx| {
        if let Some(k) = keyboard::state_of(v) {
            let st = &mut k.shortcuts;
            if let Some((id, _)) = st.last
                && !matches!(st.list.selected_row().and_then(|i| st.shown.get(i)).map(|i| &st.rows[*i]), Some(Row::Shortcut(info)) if info.id == id)
            {
                st.last = None;
            }
        }
        cx.notify();
    }));

    match &mut st.note {
        Some((_, then, seen)) if *then == ui.s.keyboard.profile => *seen = true,
        Some((_, _, true)) => st.note = None,
        _ => {}
    }
    let text = match (&st.recording, st.first, &st.note) {
        (Some(_), Some(chord), _) => olo_kit::tr!("Type the key to press after {}. Esc leaves it as it is.", chord.label(platform)),
        (Some(_), None, _) => olo_kit::words::tr("Type the keys. Esc cancels; ⌫ removes them.").to_owned(),
        (None, _, Some((note, _, _))) => note.clone(),
        (None, _, None) => olo_kit::words::tr("Return edits the selected shortcut.").to_owned(),
    };
    let can_add = st.second_target(ui.s).is_some();
    let add = ui.on_click_view(|v, cx| {
        if let Some(k) = keyboard::state_of(v) {
            k.shortcuts.commands.open(None, cx);
        }
    });
    if let Some(error) = &st.commands.error {
        ui.problem_note(error.clone());
    }
    // (Only the idle hint steps back: what to type now, and what a
    // change took, are said in full.)
    let dim = st.note.is_none() && st.recording.is_none();
    let defaults = ui.edit_click(|s| {
        s.keyboard.profile.shortcuts.clear();
        s.keyboard.profile_changed();
    });
    let clear_note = ui.on_click_view(|v, cx| {
        if let Some(k) = keyboard::state_of(v) {
            k.shortcuts.note = None;
        }
        cx.notify();
    });
    // (The note a line of its own under the list, whose caption it is,
    // nearer it than the buttons are: beside two buttons it had half
    // the width, and English's wrapped too. It wraps where a language's
    // words are longer. A section under the profile's box, more than the
    // gaps inside it: at the page's spacing, it was no further from the box
    // than the box's own rows were apart: both looks, 2026-11-29.)
    ui.add(
        div()
            .mt(px(keyboard::SECTIONS_APART - m::SPACING))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .items_center()
                    .flex_shrink_0()
                    .child(div().flex_1().min_w_0().child(&st.search))
                    .child(Button::new("Add Command…").enabled(st.recording.is_none() && !st.commands.busy && st.commands.error.is_none()).on_click(add)),
            )
            .child(div().flex_1().min_h(px(128.0)).child(list))
            .child(div().w_full().min_w_0().flex_shrink_0().child(StringView::new(text).dim(dim).wrap(true))),
    );
    ui.add(
        div()
            .flex()
            .flex_row()
            .items_center()
            // (The one shortcut's at the left, under the note about it;
            // every shortcut's at the right.)
            .justify_between()
            .gap(px(m::SPACING))
            // (Two chords in turn: the first begins a group, as ⌃⌥⌘Z does
            // Zoom's; the second picks from it.)
            .child(olo_kit::tip::on(
                olo_kit::IntoElement::into_element(Button::new("Add a Second Key").enabled(can_add).on_click(second)),
                "shortcut-second",
                "The shortcut you just gave keys can have a second, pressed after them: the first keys begin a group of shortcuts, the second picks one.",
            ))
            .child(Button::new("All Default Keys").enabled(has_own && st.recording.is_none()).on_click(move |window, cx| {
                defaults(window, cx);
                clear_note(window, cx);
            })),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the found rows are: a group's name, or a shortcut's id.
    fn names(rows: &[Row], found: &[usize]) -> Vec<&'static str> {
        found
            .iter()
            .map(|&i| match &rows[i] {
                Row::Group(g) => *g,
                Row::Shortcut(e) => e.id,
                Row::Command(..) => "command",
            })
            .collect()
    }

    #[test]
    fn search_narrows_the_list() {
        let rows = rows();
        let mut s = Settings::default();
        // A shortcut by its title: its group's heading, then only it.
        assert_eq!(names(&rows, &found(&rows, "left half", &s)), [shortcuts::HALVES, "tile-left"]);
        assert_eq!(names(&rows, &found(&rows, r#""left half""#, &s)), [shortcuts::HALVES, "tile-left"]);
        for text in ["-left", "halves -left"] {
            let hits = names(&rows, &found(&rows, text, &s));
            assert!(hits.contains(&"tile-right") && !hits.contains(&"tile-left"), "{text}");
        }
        // A group by its name: all of it, heading first.
        let rearrange: Vec<&str> = std::iter::once(shortcuts::REARRANGE).chain(SHORTCUTS.iter().filter(|i| i.group == shortcuts::REARRANGE).map(|i| i.id)).collect();
        assert_eq!(names(&rows, &found(&rows, "rearranging", &s)), rearrange);
        // By its keys as the profile has them, not as they came.
        let keys: Keys = "Ctrl+Alt+Shift+Cmd+Q".parse().unwrap();
        let label = Keys::labels(std::slice::from_ref(&keys), s.keyboard.profile.platform);
        assert!(found(&rows, &label, &s).is_empty());
        shortcuts::assign(&mut s.keyboard.profile, "tile-left", Some(keys));
        assert_eq!(names(&rows, &found(&rows, &label, &s)), [shortcuts::HALVES, "tile-left"]);
        // Nothing, and everything.
        assert!(found(&rows, "zzzz", &s).is_empty());
        assert_eq!(found(&rows, "  ", &s).len(), rows.len());
    }
}

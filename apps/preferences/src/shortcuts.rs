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
    Chord, Keys, Settings, app_keys, letters,
    shortcuts::{self, CommandShortcut, Entry, FIXED, Fixed, GROUPS, KeyboardProfile, Platform, RELEASE, Refusal, Reserved, SHORTCUTS, Shadowed, Whose},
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
    note: Option<Note>,
    /// The name being typed for the profile's Save As.
    pub saving: Option<Child<TextField>>,
    list: ListModel,
    features: u64,
    rows: Rc<Vec<Row>>,
    /// The search field above the list.
    search: Child<SearchField>,
    /// The text in the search field. Each `SearchEvent::Changed` sets
    /// this value again.
    searched: String,
    /// The rows that show (indices into `rows`).
    shown: Rc<Vec<usize>>,
    /// The search text, the profile and the keyboard's layout
    /// (`letters::generation`) that `shown` agrees with. When one of them
    /// changes, the panel finds the rows again. The panel examines the keys
    /// as the profile and the layout write them.
    shown_for: Option<(String, olo_protocol::shortcuts::KeyboardProfile, u64)>,
    /// The shortcuts that another has the keys of on this layout.
    shadowed: Rc<Vec<Shadowed>>,
    /// The profile, the layout and the keys that start one of the person's
    /// commands that `shadowed` agrees with. (Not the search text: every
    /// shortcut is weighed against every other.)
    shadowed_for: Option<(olo_protocol::shortcuts::KeyboardProfile, u64, Vec<String>)>,
}

/// What came of the last change, or why there was none, said under the
/// list.
struct Note {
    text: String,
    /// The shortcuts as the change left them: it is said only while they
    /// stand so (after Revert or Defaults it was still said, of keys that
    /// had gone back: QA 005).
    then: KeyboardProfile,
    /// Whether the panel has been drawn with them yet: the change is on
    /// its way to the settings the panel draws from as it is made.
    seen: bool,
    /// The row selected as it was said (its place in `State::rows`), of
    /// one that is only said until another is.
    row: Option<usize>,
}

impl State {
    /// The selected row's place in `rows`.
    fn selected(&self) -> Option<usize> {
        self.shown.get(self.list.selected_row()?).copied()
    }

    /// Says why nothing was changed, until another row is selected.
    fn refuse(&mut self, text: String, profile: &KeyboardProfile) {
        self.note = Some(Note { text, then: profile.clone(), seen: true, row: self.selected() });
    }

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
        // (An editor opened since they were asked for goes by those it was
        // opened on. They are asked for again when it closes.)
        self.commands.loaded = std::mem::take(&mut self.commands.saving) || self.commands.editor.is_none();
        if !self.commands.loaded {
            return;
        }
        match answer {
            Ok(commands) if commands == self.commands.rows && self.commands.editor.is_none() => self.commands.error = None,
            Ok(commands) => {
                // (The same rows with other keys leave the list where it is.)
                let moved = commands.len() != self.commands.rows.len() || self.commands.editor.is_some();
                self.rows = with_commands(&commands);
                self.commands.rows = commands;
                self.commands.editor = None;
                self.commands.error = None;
                (self.shown_for, self.shadowed_for) = (None, None);
                if moved {
                    self.list.state_mut().selected.clear();
                    self.list.scroll().set_offset(cx, point(px(0.0), px(0.0)));
                }
            }
            Err(message) => self.commands.error = Some(message),
        }
        cx.notify();
    }

    // A new search can hide the row. A profile change can also replace
    // its first key before the second click reaches us.
    fn second_target(&self, s: &Settings) -> Option<(&'static str, Chord)> {
        let (id, first) = self.last?;
        let (text, profile, ..) = self.shown_for.as_ref()?;
        if self.recording.is_some() || text != &self.searched || profile != &s.keyboard.profile {
            return None;
        }
        match &self.rows[self.selected()?] {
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
            features: olo_xdg::experimental::generation(),
            rows: Rc::new(rows()),
            search,
            searched: String::new(),
            shown: Rc::default(),
            shown_for: None,
            shadowed: Rc::default(),
            shadowed_for: None,
        }
    }
}

enum Row {
    Group(&'static str),
    Shortcut(Entry),
    /// Olo Rescue's keys, which can't be changed.
    Fixed(&'static Fixed),
    Command(usize, String, Vec<Keys>),
}

fn with_commands(commands: &[CommandShortcut]) -> Rc<Vec<Row>> {
    let mut all = Vec::new();
    if !commands.is_empty() {
        all.push(Row::Group("Commands"));
        for (i, row) in commands.iter().enumerate() {
            all.push(Row::Command(i, row.name.clone(), row.keys.iter().filter_map(|key| key.parse().ok()).collect()));
        }
    }
    all.extend(rows());
    Rc::new(all)
}

fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for g in GROUPS {
        rows.push(Row::Group(g));
        rows.extend(SHORTCUTS.iter().filter(|i| i.group == *g).filter_map(|i| shortcuts::entry(i.id)).map(Row::Shortcut));
        rows.extend(FIXED.iter().filter(|f| f.group == *g).map(Row::Fixed));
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
/// keys are written as the profile in `s` writes them, and also as it
/// would without a Hyper key: nobody types ✦. If `text` has no words, the
/// function returns all the rows.
fn found(rows: &[Row], text: &str, s: &Settings) -> Vec<usize> {
    let query = Query::parse(text, &[]);
    if query.is_empty() {
        return (0..rows.len()).collect();
    }
    let profile = &s.keyboard.profile;
    let spelled = |label: &str| shortcuts::spelled_out(label, profile).unwrap_or_default();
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
                Row::Shortcut(e) => {
                    let keys = keys_text(e, s);
                    query.words_in(&[olo_kit::words::tr(e.title), e.title, group, name, &keys, &spelled(&keys)])
                }
                Row::Fixed(f) => query.words_in(&[olo_kit::words::tr(f.title), f.title, group, name, &(f.keys)(profile.platform).label(profile.platform)]),
                Row::Command(_, title, keys) => {
                    let keys = Keys::labels_in(keys, profile);
                    query.words_in(&[title, group, name, &keys, &spelled(&keys)])
                }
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
    if keys.is_empty() { olo_kit::words::tr("None").to_owned() } else { olo_protocol::Keys::labels_in(&keys, p) }
}

/// Why `keys` do nothing on the keyboard's layout, where they don't: no key
/// types one of them, or another shortcut has them.
fn idle(whose: Whose, keys: &Keys, shadowed: &[Shadowed], commands: &[CommandShortcut]) -> Option<String> {
    let letters = letters::current();
    if let Some(c) = std::iter::once(keys.first).chain(keys.then).find_map(|chord| letters.missing(chord)) {
        return Some(olo_kit::tr!("No key types {} on this layout.", c));
    }
    let by = shadowed.iter().find(|s| s.whose == whose && s.keys == *keys)?.by;
    let title = match by {
        Whose::Entry(id) => shortcuts::entry(id).map(|e| olo_kit::words::tr(e.title)),
        Whose::Command(n) => commands.get(n).map(|c| c.name.as_str()),
    };
    Some(olo_kit::tr!("“{}” uses these keys on this layout.", title?))
}

/// What is said of Olo Rescue's keys.
const FIXED_KEYS: &str = "These keys can’t be changed. They open Olo Rescue whatever your settings are.";

/// Why a shortcut wasn't given the keys typed for it.
fn refused(why: Refusal, profile: &KeyboardProfile) -> String {
    match why {
        Refusal::Needed(keys) => olo_kit::tr!("“Release keyboard capture” always needs keys. It still has {}.", keys.label_in(profile)),
        Refusal::Release(chord) => olo_kit::tr!("{} is kept for “Release keyboard capture”. Choose other keys.", chord.label_in(profile)),
        Refusal::Reserved(Reserved::Quit, chord) => olo_kit::tr!("{} is kept for quitting Olo in an emergency. Choose other keys.", chord.label_in(profile)),
        Refusal::Reserved(Reserved::Console, chord) => olo_kit::tr!("{} is kept for switching to a text console. Choose other keys.", chord.label_in(profile)),
        Refusal::Reserved(Reserved::Rescue, chord) => olo_kit::tr!("{} is kept for Olo Rescue. Choose other keys.", chord.label_in(profile)),
        Refusal::Hardware => olo_kit::words::tr("Olo keeps these keys for typing or desktop shortcuts. Choose other keys.").to_owned(),
        Refusal::Types => {
            let [a, b, c] = match profile.platform {
                Platform::Mac => ["⌃", "⌥", "⌘"],
                Platform::Windows => ["Ctrl", "Alt", "Win"],
                Platform::Beos => ["Ctrl", "Alt", "Opt"],
            };
            olo_kit::tr!("Keys that type are kept for typing. Add {}, {} or {}.", a, b, c)
        }
    }
}

/// `changes`: how many times app_server may have changed the commands.
pub fn ui(ui: &mut Ui, server: &Server, st: &mut State, changes: u64) {
    let features = olo_xdg::experimental::generation();
    if st.features != features {
        st.features = features;
        if st.recording == Some(shortcuts::QUICK_TERMINAL) {
            st.leave_tab(server);
            server.take_recorded();
        }
        st.rows = with_commands(&st.commands.rows);
        st.list.state_mut().selected.clear();
        (st.shown_for, st.shadowed_for, st.last, st.note) = (None, None, None, None);
    }
    if st.commands.editor.is_none() && !st.commands.busy && !(st.commands.loaded && st.commands.seen == changes) && keyboard::live() {
        st.commands.seen = changes;
        st.commands.ask(ui.cx);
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
        (st.last, st.note) = (None, None);
        let profile = &ui.s.keyboard.profile;
        let command = |key: Keys| st.commands.rows.iter().find(|c| c.keys.iter().filter_map(|k| k.parse::<Keys>().ok()).any(|k| k.clashes(&key)));
        if let Some(keys) = given {
            if let Some(why) = shortcuts::refuse_keys(id, keys, profile) {
                st.refuse(refused(why, profile), profile);
            } else if let Some(row) = keys.and_then(command) {
                st.refuse(olo_kit::tr!("“{}” already uses these keys. Choose other keys.", row.name), profile);
            } else {
                let mut keyboard = ui.s.keyboard.clone();
                let taken = keyboard.record(id, keys);
                let then = keyboard.profile.clone();
                crate::prefs().edit_as("", "Shortcut", |s| s.keyboard = keyboard);
                // (Release is one chord.)
                st.last = keys.and_then(|k| k.single()).filter(|_| id != RELEASE).map(|c| (id, c));
                let taken: Vec<&str> = taken.into_iter().map(olo_kit::words::tr).collect();
                if !taken.is_empty() {
                    let text = olo_kit::tr!("{} was taken from “{}”.", keys.map(|c| c.label_in(&then)).unwrap_or_default(), taken.join("”, “"));
                    st.note = Some(Note { text, then, seen: false, row: None });
                }
            }
        }
    }

    // (A profile's defaults are its platform's, and a change to one saves
    // it: a box's own Reset emptied the list of saved profiles.)
    let resets = ui.s.keyboard.profile_resets();
    ui.settings_section_with_reset("Keyboard Profile", resets, |s| s.keyboard.reset_profile(), |ui| keyboard::profile(ui, st.saving.as_ref()));
    let s = ui.s.clone();
    let layout = letters::generation();
    if st.shadowed_for.as_ref().is_none_or(|(profile, on, starting)| *profile != s.keyboard.profile || *on != layout || *starting != s.keyboard.command_keys) {
        st.shadowed = Rc::new(shortcuts::shadowed_in_list(&s.keyboard.profile, &st.commands.rows, &s.keyboard.command_keys, &letters::current()));
        st.shadowed_for = Some((s.keyboard.profile.clone(), layout, s.keyboard.command_keys.clone()));
    }
    if st.shown_for.as_ref().is_none_or(|(text, profile, on)| *text != st.searched || *profile != s.keyboard.profile || *on != layout) {
        let selected = st.list.selected_row().and_then(|i| st.shown.get(i)).copied();
        st.shown = Rc::new(found(&st.rows, &st.searched, &s));
        let selected = selected.and_then(|old| st.shown.iter().position(|i| *i == old)).or_else(|| st.shown.iter().position(|i| !matches!(st.rows[*i], Row::Group(_))));
        st.list.state_mut().selected.clear();
        if let Some(index) = selected {
            st.list.select_row(index);
        }
        st.shown_for = Some((st.searched.clone(), s.keyboard.profile.clone(), layout));
    }
    let rows = st.rows.clone();
    let shown = st.shown.clone();
    let shadowed = st.shadowed.clone();
    let commands = st.commands.rows.clone();
    let has_own = !s.keyboard.profile.shortcuts.is_empty();
    let recording = st.recording;
    let has_first = st.first;
    let n = shown.len();
    let server2 = server.clone();
    let open = ui.on_view(move |v, i: &usize, cx| {
        let Some(st) = keyboard::state_of(v).map(|k| &mut k.shortcuts) else { return };
        let row = st.shown.get(*i).and_then(|r| st.rows.get(*r));
        if let Some(Row::Fixed(_)) = row {
            if st.recording.take().is_some() {
                server2.record_shortcut(false);
            }
            (st.first, st.last) = (None, None);
            if let Some(s) = &crate::prefs().settings {
                st.refuse(olo_kit::words::tr(FIXED_KEYS).to_owned(), &s.keyboard.profile);
            }
            cx.notify();
            return;
        }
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
    let profile = s.keyboard.profile.clone();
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
        let (assigned, fixed);
        let (whose, keys) = match row {
            Row::Command(n, _, keys) => (Whose::Command(*n), keys.as_slice()),
            Row::Shortcut(info) => {
                assigned = info.keys(&s.keyboard.profile);
                (Whose::Entry(info.id), assigned.as_slice())
            }
            Row::Fixed(f) => {
                fixed = [Keys::from((f.keys)(profile.platform))];
                (Whose::Entry(f.id), fixed.as_slice())
            }
            Row::Group(_) => return,
        };
        // (A shortcut that can't be pressed on this layout is dim, and its
        // tip says why. One with other keys that can be is as the rest.)
        let mut idle = keys.iter().map(|keys| idle(whose, keys, &shadowed, &commands)).collect::<Option<Vec<_>>>().unwrap_or_default();
        if !idle.is_empty() {
            let why = idle.swap_remove(0);
            cell.text_color = style::disabled_text(&p);
            olo_kit::cut::note(g, why.clone().into(), cell.bounds);
            if cell.column == 2 {
                cell.say(why);
            }
        }
        if cell.column == 0 {
            match row {
                Row::Shortcut(info) => cell.text(g, olo_kit::words::tr(info.title)),
                Row::Command(_, title, _) => cell.text(g, title.clone()),
                Row::Fixed(f) => {
                    let (title, font) = (olo_kit::words::tr(f.title), style::ui_font(FontWeight::NORMAL));
                    let named = px(m::CELL_INSET) + style::text_width(title, style::PLAIN_SIZE, font.clone());
                    let mark = format!(" · {}", olo_kit::words::tr("Can’t be changed"));
                    let room = cell.bounds.size.width - px(m::CELL_INSET) - named;
                    style::label_whole(g, cell.bounds.left() + named, cell.bounds.center().y, mark, style::PLAIN_SIZE, font.clone(), style::secondary_on(&p, cell.ground), room);
                    cell.text_read_as(g, title, olo_kit::tr!("{}, can’t be changed", title), font, cell.text_color);
                }
                Row::Group(_) => {}
            }
            return;
        }
        if matches!(row, Row::Shortcut(info) if recording == Some(info.id)) {
            if cell.column == 1 {
                let text = has_first.map(|chord| format!("{}  …", chord.label_in(&profile))).unwrap_or_else(|| olo_kit::words::tr("Type the keys…").to_owned());
                cell.say(text.clone());
                waiting_field(g, cell.bounds, &text, has_first.is_some(), &p);
            }
            return;
        }
        // Alternatives stay together. Only a single sequence can be
        // split across columns without losing which strokes go together.
        let text = match (keys, cell.column) {
            ([key], 1) => key.first.label_in(&profile),
            ([key], _) => key.then.map(|c| c.label_in(&profile)).unwrap_or_default(),
            ([], 1) => olo_kit::words::tr("None").to_owned(),
            (_, 1) => Keys::labels_in(keys, &profile),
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

    let selected = st.selected();
    match &mut st.note {
        Some(note) if note.row.is_some() && note.row != selected => st.note = None,
        Some(note) if note.then == ui.s.keyboard.profile => note.seen = true,
        Some(Note { seen: true, .. }) => st.note = None,
        _ => {}
    }
    let tr = |text: &'static str| olo_kit::words::tr(text).to_owned();
    let text = match (&st.recording, st.first, &st.note) {
        (Some(_), Some(chord), _) => olo_kit::tr!("Type the key to press after {}. Esc leaves it as it is.", chord.label_in(&ui.s.keyboard.profile)),
        (Some(id), None, _) if *id == RELEASE => tr("Type the keys. Esc cancels."),
        (Some(_), None, _) => tr("Type the keys. Esc cancels; ⌫ removes them."),
        (None, _, Some(note)) => note.text.clone(),
        (None, _, None) => match selected.map(|i| &st.rows[i]) {
            Some(Row::Shortcut(e)) if e.id == RELEASE => tr("Return edits these keys. They take the keyboard back from an app that captured it."),
            Some(Row::Shortcut(e)) if e.id == shortcuts::QUICK_TERMINAL => tr("Return edits the shortcut for the desktop’s Rex profile."),
            Some(Row::Fixed(_)) => tr(FIXED_KEYS),
            _ => tr("Return edits the selected shortcut."),
        },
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
mod tests;

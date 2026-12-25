//! Other Layouts…: every layout xkb has, found by its name, by xkb's name
//! for it, or by a country or a language, with a picture of what its keys
//! type.

use std::sync::{Arc, Mutex};

use olo_kit::{
    Child, ClickEvent, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, Pixels, Point, Styled as _, View, WindowHandle, WindowOptions, div,
    keyboard_layout, metrics as m, px, style, tr,
    widgets::{Button, Column, ColumnListView, EmptyState, ListModel, StringView, TextControl, TextField, TextFieldEvent, list_height, text_field},
    words::{self, tr},
};
use olo_protocol::letters::Typed;
use olo_system::xkb_registry::{self, Entry, Places, Regions};
use unicode_normalization::{UnicodeNormalization as _, char::is_combining_mark};

use super::{
    Named, choose, error_ink, name, ours,
    picture::{PICTURE, picture},
    problem,
};
use crate::{keyboard::Told, prefs};

static OPEN: Mutex<Option<WindowHandle<Dialog>>> = Mutex::new(None);

/// How wide what it shows is.
const WIDTH: f32 = 446.0;
/// Between one thing in it and the next.
const APART: f32 = 10.0;
/// The line under the list.
const LINE: f32 = 16.0;
/// How many of the list's rows show, and how many still do on a short
/// screen.
const ROWS: usize = 10;
const FEWEST: usize = 5;

pub fn open(told: Arc<Mutex<Told>>) {
    let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(w) = open.as_ref().filter(|w| w.is_open()) {
        olo_kit::raise(Some(w));
        return;
    }
    *open = Some(olo_kit::open_window(options(), move |cx| Dialog::new(told, cx)));
}

pub fn options() -> WindowOptions {
    let across = WIDTH + 2.0 * m::WINDOW_INSET;
    let controls = 2.0 * m::CONTROL_HEIGHT + LINE + PICTURE + 4.0 * APART;
    WindowOptions::new(tr("Keyboard Layouts"), across, 2.0 * m::WINDOW_INSET + controls + list_height(ROWS, m::LIST_ROW, false)).dialog()
}

/// `text` as it is looked for: without case or accents.
fn folded(text: &str) -> String {
    text.nfd().filter(|c| !is_combining_mark(*c)).flat_map(char::to_lowercase).collect()
}

/// Whether a word in `text` begins with `word`. (Chinese, Japanese and
/// Korean are written without spaces: there it may be anywhere.)
fn has(text: &str, word: &str) -> bool {
    let anywhere = word.starts_with(|c| c >= '\u{1100}');
    text.match_indices(word).any(|(at, _)| anywhere || !text[..at].ends_with(char::is_alphanumeric))
}

fn words_of(folded: &str) -> Vec<&str> {
    folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect()
}

/// A layout, and all it is found by, folded.
struct Found {
    entry: Entry,
    by: String,
}

/// A row of the list.
#[derive(Clone, Copy, PartialEq)]
enum Row {
    /// A layout, by its place in [`Layouts::all`]; and where the search
    /// named another country it does for ([`Layouts::abroad`]), that one.
    Layout(usize, Option<usize>),
    /// "Rare Layouts", over them.
    Rare,
}

/// Every layout.
pub struct Layouts {
    /// By name, the rare ones after the rest.
    all: Vec<Found>,
    /// The countries whose own layouts type English: what each is called,
    /// and what it is found by.
    english: Vec<(String, String)>,
    /// What English (US) is found by.
    us: String,
    /// The language Olo speaks, as xkb has it.
    language: &'static str,
}

impl Layouts {
    /// Blocks: it reads the names of the countries and languages.
    fn read(names: Option<Arc<[Entry]>>, language: &'static words::Language) -> Layouts {
        let places = Places::here();
        let entries = names.map_or_else(|| xkb_registry::entries(&places, language.locale, tr("English (US)")), |names| names.to_vec());
        let regions = xkb_registry::regions(&places, language.locale, &entries);
        Layouts::of(entries, &regions, language)
    }

    fn of(mut entries: Vec<Entry>, regions: &Regions, language: &'static words::Language) -> Layouts {
        let compare = olo_kit::files::name_comparison(language.code);
        // (Without its last bracket: “German (Austria)” comes before
        // “German (Austria, Macintosh)”.)
        let open = |name: &str| name.trim_end_matches([')', '）']).len();
        entries.sort_by(|a, b| a.rare.cmp(&b.rare).then_with(|| compare(&a.name[..open(&a.name)], &b.name[..open(&b.name)])));

        let mut english: Vec<(String, String)> = Vec::new();
        for country in entries.iter().filter(|e| e.layout != "us" && !e.rare && e.languages.iter().any(|l| l == "eng")).flat_map(|e| &e.countries) {
            let Some((first, names)) = regions.countries.get(country).and_then(|names| Some((names.first()?, names))) else { continue };
            if !english.iter().any(|(name, _)| name == first) {
                english.push((first.clone(), folded(&format!("{country}\n{}", names.join("\n")))));
            }
        }
        let all: Vec<Found> = entries
            .into_iter()
            .map(|entry| {
                let named = |codes: &[String], names: &std::collections::HashMap<String, Vec<String>>| {
                    codes.iter().flat_map(|code| std::iter::once(code.clone()).chain(names.get(code).cloned().unwrap_or_default())).collect::<Vec<_>>().join("\n")
                };
                let (countries, languages) = (named(&entry.countries, &regions.countries), named(&entry.languages, &regions.languages));
                Found { by: folded(&[&entry.name, &entry.english, &entry.layout, &entry.variant, &countries, &languages].map(String::as_str).join("\n")), entry }
            })
            .collect();
        let us = all.iter().find(|f| f.entry.is("us", "")).map(|f| f.by.clone()).unwrap_or_default();
        let language = match language.code {
            "de" => "deu",
            "es" => "spa",
            "fr" => "fra",
            "hi" => "hin",
            "it" => "ita",
            "ja" => "jpn",
            "ko" => "kor",
            "nl" => "nld",
            "pt-BR" => "por",
            "ru" => "rus",
            "zh-Hans" | "zh-Hant" => "zho",
            _ => "eng",
        };
        Layouts { all, english, us, language }
    }

    /// The layouts every word of `typed` finds, in any order. With none
    /// typed, all but the rare ones.
    fn find(&self, typed: &str) -> Vec<Row> {
        let typed = folded(typed);
        let words = words_of(&typed);
        let mut rows = Vec::new();
        for (at, found) in self.all.iter().enumerate() {
            let here = words.iter().all(|w| has(&found.by, w));
            let country = if here { None } else { self.abroad(found, &words) };
            if !(here || country.is_some()) || (found.entry.rare && words.is_empty()) {
                continue;
            }
            if found.entry.rare && !rows.contains(&Row::Rare) {
                rows.push(Row::Rare);
            }
            rows.push(Row::Layout(at, country));
        }
        rows
    }

    /// The country `words` name beside a variant of the US layout, where
    /// that country's own layout types English too: xkb has no Dvorak for
    /// Australia, and its keyboards use the US one. Its name alone doesn't
    /// find them, nor what every US layout is found by.
    fn abroad(&self, found: &Found, words: &[&str]) -> Option<usize> {
        if found.entry.layout != "us" || found.entry.variant.is_empty() {
            return None;
        }
        let (own, rest): (Vec<&str>, Vec<&str>) = words.iter().partition(|w| has(&found.by, w));
        if own.iter().all(|w| has(&self.us, w)) {
            return None;
        }
        self.english.iter().position(|(_, by)| rest.iter().all(|w| has(by, w)))
    }

    /// Which of `rows`, found by `typed`, to select: `now`, or else the
    /// shortest name. One of the person's own language goes first where its
    /// name has a word typed: English (Dvorak) for “dvorak”, but not
    /// English (intl., with AltGr dead keys) for “german”, which it types
    /// too. Then one found by its own names, before one found through a
    /// country: English (UK, Dvorak) for “united kingdom dvorak”.
    fn best(&self, rows: &[Row], typed: &str, now: &Named) -> Option<usize> {
        let typed = folded(typed);
        let own = |e: &Entry| e.languages.iter().any(|l| l == self.language) && words_of(&typed).iter().any(|w| has(&folded(&e.name), w));
        let layouts = || rows.iter().enumerate().filter_map(|(i, row)| if let Row::Layout(at, country) = row { Some((i, &self.all[*at].entry, country.is_some())) } else { None });
        let here = layouts().find(|(_, e, abroad)| !abroad && e.is(&now.0, &now.1));
        let short = || layouts().min_by_key(|(_, e, abroad)| (e.rare, !own(e), *abroad, e.name.chars().count()));
        here.or_else(short).map(|(i, ..)| i)
    }
}

pub enum Msg {
    Read(Box<Layouts>),
    /// What a layout's keys type. None where xkb can't load it.
    Looked(Named, Option<Typed>),
}

pub struct Dialog {
    told: Arc<Mutex<Told>>,
    search: Child<TextField>,
    list: ListModel,
    /// None while they are read.
    layouts: Option<Box<Layouts>>,
    rows: Vec<Row>,
    /// The layout last compiled, and what its keys type.
    looked: Option<(Named, Option<Typed>)>,
    /// One is being compiled.
    looking: bool,
    /// Use Layout was pressed before the layout was compiled.
    using: bool,
}

/// The settings' layout, and whether it is the computer's own.
fn now() -> (Named, bool) {
    prefs().settings.as_ref().map_or((ours(), false), |s| ((s.keyboard.layout.clone(), s.keyboard.variant.clone()), s.keyboard.layout_from_computer()))
}

impl Dialog {
    fn new(told: Arc<Mutex<Told>>, cx: &mut Cx<Self>) -> Dialog {
        let (names, language) = (super::names(), words::current());
        cx.work(move || Box::new(Layouts::read(names, language)), Msg::Read);
        Dialog::unread(told, cx)
    }

    /// Without the layouts.
    fn unread(told: Arc<Mutex<Told>>, cx: &mut Cx<Self>) -> Dialog {
        let search = text_field(cx, |f| f.hint("Language, country or layout").name("Search"));
        search.focus(cx);
        cx.subscribe(&search, |v: &mut Dialog, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Changed => v.find(cx),
            TextFieldEvent::Entered => v.use_layout(cx),
            TextFieldEvent::Typed(_) => {}
        });
        Dialog { told, search, list: ListModel::new(false), layouts: None, rows: Vec::new(), looked: None, looking: false, using: false }
    }

    fn find(&mut self, cx: &mut Cx<Self>) {
        let Some(layouts) = &self.layouts else { return };
        let typed = self.search.read(cx).text().to_owned();
        self.rows = layouts.find(&typed);
        match layouts.best(&self.rows, &typed, &now().0) {
            Some(row) => {
                self.list.select_row(row);
                // (On whole rows: with the one after it, it takes as many of
                // the ten as are left over and under it.)
                self.list.scroll().reveal_in_middle(cx, px(row as f32 * m::LIST_ROW), px((row + 2) as f32 * m::LIST_ROW));
            }
            None => self.list.state_mut().selected.clear(),
        }
        self.selected_now(cx);
    }

    /// Up and Down, by `by` rows: past "Rare Layouts", which is none.
    fn step(&mut self, by: isize, cx: &mut Cx<Self>) {
        let (Some(at), Some(last)) = (self.list.selected_row(), self.rows.len().checked_sub(1)) else { return };
        let mut to = at.saturating_add_signed(by).min(last);
        if self.rows[to] == Row::Rare {
            to = if by > 0 || to == 0 { to + 1 } else { to - 1 };
        }
        self.list.select_row(to);
        self.list.scroll().reveal(cx, px(to as f32 * m::LIST_ROW), px((to + 1) as f32 * m::LIST_ROW));
        self.selected_now(cx);
    }

    fn selected(&self) -> Option<(&Entry, Option<usize>)> {
        let Row::Layout(at, country) = self.rows.get(self.list.selected_row()?)? else { return None };
        Some((&self.layouts.as_ref()?.all[*at].entry, *country))
    }

    fn selected_layout(&self) -> Option<Named> {
        self.selected().map(|(e, _)| (e.layout.clone(), e.variant.clone()))
    }

    /// Another layout is selected.
    fn selected_now(&mut self, cx: &mut Cx<Self>) {
        self.using = false;
        self.look(cx);
        cx.invalidate();
    }

    /// Have the selected layout compiled for the picture, one at a time: the
    /// picture stays as it was until then.
    fn look(&mut self, cx: &mut Cx<Self>) {
        let Some(layout) = self.selected_layout().filter(|l| !self.looking && self.looked.as_ref().is_none_or(|(of, _)| of != l)) else { return };
        self.looking = true;
        cx.work(
            move || {
                let typed = keyboard_layout(&layout.0, &layout.1);
                (layout, typed)
            },
            |(layout, typed)| Msg::Looked(layout, typed),
        );
    }

    /// The selected layout was compiled and doesn't load.
    fn broken(&self) -> bool {
        self.looked.as_ref().is_some_and(|(layout, typed)| typed.is_none() && self.selected_layout().as_ref() == Some(layout))
    }

    fn can_use(&self) -> bool {
        let (now, follows) = now();
        let unloaded = || self.told.lock().unwrap_or_else(|e| e.into_inner()).layouts.as_ref().is_some_and(|t| t.in_use != now);
        !self.broken() && self.selected_layout().is_some_and(|l| follows || l != now || unloaded())
    }

    /// Type with the layout selected from now on, unless it doesn't load.
    fn use_layout(&mut self, cx: &mut Cx<Self>) {
        let Some(layout) = self.selected_layout().filter(|_| self.can_use()) else { return };
        if self.looked.as_ref().is_none_or(|(of, _)| *of != layout) {
            self.using = true;
            return;
        }
        super::send(|s| choose(s, Some(layout), None));
        cx.close_window();
    }

    /// The line under the list, and whether it says what went wrong.
    fn line(&self, cx: &Cx<Self>) -> (String, bool) {
        let Some(layouts) = &self.layouts else { return (String::new(), false) };
        if let Some((entry, country)) = self.selected() {
            if self.broken() {
                let told = self.told.lock().unwrap_or_else(|e| e.into_inner());
                let in_use = told.layouts.as_ref().map_or_else(|| now().0, |t| t.in_use.clone());
                return (problem(&entry.name, &name(super::names().as_deref(), &in_use)), true);
            }
            if let Some(country) = country {
                return (tr!("{}: keyboards there use {} too.", layouts.english[country].0, entry.name), false);
            }
        }
        let n = self.rows.iter().filter(|row| **row != Row::Rare).count() as u64;
        let all = self.search.read(cx).text().trim().is_empty();
        let said = match (n, all) {
            (0, _) => String::new(),
            (_, true) => words::count(n, "1 layout. Search finds rare ones too.", "{n} layouts. Search finds rare ones too."),
            _ => words::count(n, "1 layout", "{n} layouts"),
        };
        (said, false)
    }
}

impl View for Dialog {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Read(layouts) => {
                self.layouts = Some(layouts);
                self.find(cx);
            }
            Msg::Looked(layout, typed) => {
                self.looking = false;
                if self.selected_layout().as_ref() != Some(&layout) {
                    return self.look(cx);
                }
                self.looked = Some((layout, typed));
                if std::mem::take(&mut self.using) {
                    self.use_layout(cx);
                }
                cx.invalidate();
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let list = ColumnListView::new(cx, "keyboard-layouts", &self.list, vec![Column::new("Layout", 120.0)], self.rows.len(), |v: &Dialog, cell, g| {
            let Some(row) = v.rows.get(cell.row) else { return };
            match row {
                Row::Layout(at, _) => {
                    let Some(layouts) = &v.layouts else { return };
                    cell.text(g, layouts.all[*at].entry.name.clone());
                }
                Row::Rare => {
                    let p = olo_kit::theme::palette();
                    cell.text_with(g, tr("Rare Layouts"), style::ui_font(FontWeight::NORMAL), style::secondary_on(&p, p.document_background));
                }
            }
        })
        .no_header()
        .keyboard(false)
        .driven(self.search.is_focused(cx))
        .row_key(|v: &Dialog, row| match v.rows.get(row) {
            Some(Row::Layout(at, _)) => *at as u64,
            _ => u64::MAX,
        })
        .on_press(cx.asks(|v: &mut Dialog, &(row, _): &(usize, Point<Pixels>), _| v.rows.get(row) == Some(&Row::Rare)))
        .on_select(cx.listener(|v: &mut Dialog, _: &(), cx| v.selected_now(cx)))
        .on_open(cx.listener(|v: &mut Dialog, _: &usize, cx| v.use_layout(cx)));
        let mut well = div().relative().flex_1().min_h(px(list_height(FEWEST, m::LIST_ROW, false))).flex().flex_col().child(list);
        if let Some(layouts) = self.layouts.as_ref().filter(|_| self.rows.is_empty()) {
            let why = if layouts.all.is_empty() { "Olo couldn’t read this computer’s list of keyboard layouts." } else { "Try a language, a country or a layout’s name." };
            well = well.child(div().absolute().inset_0().child(EmptyState::new("No Layouts Found").icon("keyboard").detail(why)));
        }
        let (line, wrong) = self.line(cx);
        let line = StringView::new(line).height(LINE).cut_words(true);
        let line = if wrong { line.color(error_ink()) } else { line.dim(true) };
        let typed = if self.rows.is_empty() { None } else { self.looked.as_ref().and_then(|(_, typed)| typed.as_ref()) };
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(APART))
            .capture_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.modifiers.modified() {
                    return;
                }
                let page = v.list.rows_bounds().size.height / px(m::LIST_ROW);
                match e.keystroke.key.as_str() {
                    "down" => v.step(1, cx),
                    "up" => v.step(-1, cx),
                    "pagedown" => v.step(page as isize, cx),
                    "pageup" => v.step(-(page as isize), cx),
                    "escape" => cx.close_window(),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(TextControl::new(cx, &self.search).label("Search:"))
            .child(well)
            .child(div().h(px(LINE)).flex_shrink_0().child(line))
            .child(picture(typed))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .justify_end()
                    .gap(px(m::SPACING))
                    .child(Button::new("Cancel").min_width(m::BUTTON_MIN_WIDTH).on_click(cx.listener(|_: &mut Self, _: &ClickEvent, cx| cx.close_window())))
                    .child(Button::new("Use Layout").default(true).enabled(self.can_use()).min_width(m::BUTTON_MIN_WIDTH).on_click(cx.listener(|v: &mut Self, _: &ClickEvent, cx| v.use_layout(cx)))),
            )
            .into_element()
    }
}

#[cfg(test)]
impl Dialog {
    /// With `entries` read, `typed` searched for and the layout found
    /// compiled.
    pub fn made_up(entries: Vec<Entry>, typed: &'static str, cx: &mut Cx<Self>) -> Dialog {
        let mut dialog = Dialog::unread(Default::default(), cx);
        dialog.search.update(cx, |f, cx| f.set_text(typed, cx));
        dialog.layouts = Some(Box::new(Layouts::of(entries, &tests::regions(), words::current())));
        dialog.find(cx);
        dialog.looked = dialog.selected_layout().map(|l| (l.clone(), keyboard_layout(&l.0, &l.1)));
        dialog
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The made-up layouts' countries and languages.
    pub fn regions() -> Regions {
        let named = |names: &[(&str, &str)]| names.iter().map(|(code, name)| (code.to_string(), vec![name.to_string()])).collect();
        Regions {
            countries: named(&[("US", "United States"), ("AU", "Australia"), ("AT", "Austria"), ("DE", "Germany"), ("FR", "France"), ("GB", "United Kingdom"), ("RU", "Russia"), ("TR", "Türkiye")]),
            languages: named(&[("eng", "English"), ("deu", "German"), ("fra", "French"), ("rus", "Russian"), ("tur", "Turkish")]),
        }
    }

    /// What a search shows, and what it selects: a layout is found by any
    /// of its names, a country with no Dvorak of its own by the word that
    /// names one, and a rare layout only when looked for, after the rest.
    #[test]
    fn a_search_finds_a_layout_by_country_language_and_name() {
        let layouts = Layouts::of(super::super::made_up(), &regions(), words::language("en").unwrap());
        let look_with = |typed: &str, now: &Named| {
            let rows = layouts.find(typed);
            let name = |row: &Row| match row {
                Row::Layout(at, country) => layouts.all[*at].entry.name.clone() + &country.map(|c| format!(", {}", layouts.english[c].0)).unwrap_or_default(),
                Row::Rare => "(rare)".into(),
            };
            let best = layouts.best(&rows, typed, now).map(|i| name(&rows[i])).unwrap_or_default();
            (rows.iter().map(name).collect::<Vec<_>>(), best)
        };
        let look = |typed: &str| look_with(typed, &ours());
        let (all, best) = look("");
        assert_eq!((all.len(), all[0].as_str(), best.as_str()), (16, "English (Australia)", "English (US)"));
        assert!(!all.iter().any(|name| name.contains("rare") || name.contains("Dvorak, Macintosh")), "{all:?}");

        let german = ["English (intl.)", "German", "German (Austria)", "German (Dvorak)", "German (Macintosh, no dead keys)"].map(String::from).to_vec();
        assert_eq!(look("german"), (german, "German".into()));
        assert_eq!(look("dvorak").1, "English (Dvorak)");
        assert_eq!(look("AUSTRIA").0, ["German (Austria)"]);
        assert_eq!(look("turkiye"), (vec!["Turkish".into()], "Turkish".into()));

        let dvorak = ["English (Dvorak), Australia", "English (programmer Dvorak), Australia", "(rare)", "English (Dvorak, Macintosh), Australia"].map(String::from).to_vec();
        assert_eq!(look("australia dvorak"), (dvorak.clone(), dvorak[0].clone()));
        assert_eq!(look("dvorak australia").0, dvorak);
        // (A country with a Dvorak of its own: that one, of all it finds.)
        let (found, best) = look("united kingdom dvorak");
        assert!(found.contains(&"English (Dvorak), United Kingdom".into()), "{found:?}");
        assert_eq!(best, "English (UK, Dvorak)");
        // (Also for who types with the US one, which is found for others.)
        let dvorak_now = ("us".into(), "dvorak".into());
        assert_eq!(look_with("united kingdom dvorak", &dvorak_now).1, "English (UK, Dvorak)");
        assert_eq!(look_with("dvorak", &dvorak_now).1, "English (Dvorak)");
        assert_eq!(look("australia").0, ["English (Australia)"]);
        // (Every US layout is found by these: neither names a variant.)
        assert_eq!(look("australia english").0, ["English (Australia)"]);
        assert_eq!(look("france dvorak"), (vec![], String::new()));
    }
}

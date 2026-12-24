//! Keyboard ▸ Typing's Keyboard layout: the computer's own, which Olo starts with
//! and follows, or one the person names, from the short list in its menu or
//! from all that xkb has (dialog.rs). Under it, what the computer does that
//! the menu can't say.

pub mod dialog;
mod picture;

use std::{
    rc::Rc,
    sync::{Arc, Mutex},
};

use olo_kit::{
    Hsla, ParentElement as _, SharedString, Styled as _, div,
    menu::Menu,
    metrics as m, px, style, tr,
    widgets::{MenuField, StringView},
    words,
};
use olo_protocol::{ComputerLayout, KeyboardLayouts, KeyboardSettings, Settings, letters::Letters};
use olo_system::xkb_registry::{self, Entry, Places};
use olo_theme::readable;

use crate::{Msg, form::Ui, keyboard::Told, prefs};

/// The menu's label. (Windows' `Layout:` is how windows are laid out,
/// another word in Japanese and Korean.)
pub const LABEL: &str = "Keyboard layout:";

/// The menu's layouts, and what each is called until xkb's own names are
/// read, or where they can't be.
const COMMON: [(&str, &str); 20] = [
    ("us", "English (US)"),
    ("gb", "English (UK)"),
    ("au", "English (Australia)"),
    ("ca", "French (Canada)"),
    ("de", "German"),
    ("fr", "French"),
    ("es", "Spanish"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("br", "Portuguese (Brazil)"),
    ("nl", "Dutch"),
    ("se", "Swedish"),
    ("no", "Norwegian"),
    ("dk", "Danish"),
    ("fi", "Finnish"),
    ("ch", "Swiss"),
    ("pl", "Polish"),
    ("cz", "Czech"),
    ("ru", "Russian"),
    ("jp", "Japanese"),
];

/// A layout and its variant, as xkb names them.
type Named = (String, String);

/// Olo's own layout, where the computer has none it can go by.
fn ours() -> Named {
    ("us".into(), String::new())
}

fn of(layout: &ComputerLayout) -> Named {
    (layout.layout.clone(), layout.variant.clone())
}

/// The computer's layout that Olo goes by from its next start.
pub fn followed(told: &KeyboardLayouts) -> Named {
    ComputerLayout::followed(&told.computer).map_or_else(ours, of)
}

/// The names of xkb's layouts in the person's language. None while a thread
/// reads them; Preferences' windows show themselves again after.
fn names() -> Option<Arc<[Entry]>> {
    static READ: Mutex<(&str, Option<Arc<[Entry]>>)> = Mutex::new(("", None));
    let locale = words::current().locale;
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    if read.0 != locale {
        *read = (locale, cfg!(test).then(|| made_up().into()));
        if read.1.is_none() {
            let proxy = olo_kit::proxy();
            olo_kit::pool::run(move || {
                let entries = xkb_registry::entries(&Places::here(), locale, words::tr("English (US)")).into();
                let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
                if read.0 == locale {
                    read.1 = Some(entries);
                    proxy.send(Msg::Redraw);
                }
            })
            .detach();
        }
    }
    read.1.clone()
}

/// What `layout` is called.
fn name(names: Option<&[Entry]>, (layout, variant): &Named) -> String {
    let names = names.unwrap_or_default();
    match COMMON.iter().find(|(id, _)| id == layout && variant.is_empty() && !names.iter().any(|e| e.is(layout, ""))) {
        Some((_, name)) => words::tr(name).to_owned(),
        None => xkb_registry::called(names, layout, variant),
    }
}

/// Names one after another: "German, French and Spanish".
fn listed(mut names: Vec<String>) -> String {
    let last = names.pop().unwrap_or_default();
    let Some(first) = names.into_iter().reduce(|all, name| tr!("{}, {}", all, name)) else { return last };
    tr!("{} and {}", first, last)
}

/// What to say where `layout` can't be loaded.
fn problem(layout: &str, in_use: &str) -> String {
    tr!("Couldn’t load {}. Olo is using {}.", layout, in_use)
}

/// The ink of what went wrong, on a panel.
fn error_ink() -> Hsla {
    let p = olo_kit::theme::palette();
    style::c(readable(p.failure, p.panel_background, 4.5))
}

/// How shortcuts name the keys of `keyboard`'s layout. None where xkb can't
/// load it. Blocks: it compiles the layout.
pub fn letters(keyboard: &KeyboardSettings) -> Option<Letters> {
    olo_kit::keyboard_layout(&keyboard.layout, &keyboard.variant).map(Letters::of)
}

/// The menu and what stands under it.
struct Row {
    /// "This Computer: German".
    computer: String,
    layouts: Vec<Named>,
    /// Which of `layouts` is ticked: the one the person chose, or the one
    /// Olo had from the computer, which has another by now. None while the
    /// computer's is in use.
    chosen: Option<usize>,
    problem: Option<String>,
    notes: Vec<String>,
}

impl Row {
    fn of(keyboard: &KeyboardSettings, told: Option<&KeyboardLayouts>, names: Option<&[Entry]>) -> Row {
        let name = |layout: &Named| name(names, layout);
        let set = (keyboard.layout.clone(), keyboard.variant.clone());
        let follows = keyboard.layout_from_computer();
        // (Until app_server says: the settings have the layout followed.)
        let theirs = told.map_or(&[][..], |t| &t.computer);
        let followed = match told {
            None if follows => Some(set.clone()),
            _ => ComputerLayout::followed(theirs).map(of),
        };
        // (Listed before the one followed, and passed over.)
        let broken = theirs.iter().take_while(|l| !l.latin).find(|l| !l.loads).map(of);
        let theirs_now = followed.clone().unwrap_or_else(ours);
        let shown = broken.clone().unwrap_or_else(|| theirs_now.clone());
        let behind = follows && theirs_now != set;
        let by_name = !follows || behind;

        let others: Vec<Named> = theirs.iter().filter(|l| l.loads).map(of).filter(|l| Some(l) != followed.as_ref()).collect();
        let mut layouts: Vec<Named> = COMMON.iter().map(|(id, _)| (id.to_string(), String::new())).collect();
        let mut first: Vec<Named> = Vec::new();
        for layout in std::iter::once(&set).filter(|_| by_name).chain(&others) {
            if !layouts.contains(layout) && !first.contains(layout) {
                first.push(layout.clone());
            }
        }
        layouts.splice(0..0, first);
        let chosen = layouts.iter().position(|l| by_name && *l == set);

        let mut row = Row { computer: tr!("This Computer: {}", name(&shown)), layouts, chosen, problem: None, notes: Vec::new() };
        // (Said of the settings as they are here, not of the ones before
        // a choice app_server has yet to answer.)
        let Some(told) = told.filter(|t| t.set == set) else { return row };
        let unloaded = (told.in_use != set).then(|| set.clone()).or(broken.filter(|_| follows));
        row.problem = unloaded.map(|layout| problem(&name(&layout), &name(&told.in_use)));
        let changed = behind && row.problem.is_none();
        if changed {
            row.notes.push(tr!("This computer’s layout is now {}. Olo uses it the next time it starts. To use it now, choose it above.", name(&theirs_now)));
        }
        // (Why Olo is on English (US) is said where it is: beside an error,
        // it may be on another.)
        if follows && !behind && !others.is_empty() && (followed.is_some() || row.problem.is_none()) {
            let (one, names) = (others.len() == 1, listed(others.iter().map(name).collect()));
            row.notes.push(match (followed.is_some(), one) {
                (true, _) => tr!("This computer also lists {}. To use another layout, choose it above.", names),
                (false, true) => tr!("This computer lists {}, which doesn’t type A to Z. Olo is using English (US).", names),
                (false, false) => tr!("This computer lists {}, which don’t type A to Z. Olo is using English (US).", names),
            });
        }
        let login = ComputerLayout::followed(&told.login).map_or_else(ours, of);
        if login != told.in_use && !(changed && login == theirs_now) {
            row.notes.push(tr!("The login screen uses this computer’s layout, {}.", name(&login)));
        }
        row
    }
}

/// Have app_server type with a layout, the one it has already too: it may
/// not have loaded.
fn send(set: impl FnOnce(&mut Settings)) {
    prefs().choose_layout(&format!("“{}”", words::label_name(words::tr(LABEL))), set);
}

/// `chosen` in `settings`: the layout, or None for the computer's, which is
/// `theirs` as far as is known. (app_server looks again.)
fn choose(settings: &mut Settings, chosen: Option<Named>, theirs: Option<Named>) {
    let keyboard = &mut settings.keyboard;
    keyboard.layout_from_computer = Some(chosen.is_none());
    if let Some(layout) = chosen.or(theirs) {
        (keyboard.layout, keyboard.variant) = layout;
    }
}

/// The layout a window of Keyboard opened on, for Revert.
#[derive(Default)]
pub struct Opened {
    /// Whether the computer had another layout by then than the one Olo had
    /// from it. None until app_server has said.
    behind: Option<bool>,
}

impl Opened {
    /// What Revert goes back to (`opened`), with the settings as they are
    /// `now`. A layout Olo had from the computer, which has another by then,
    /// is gone back to by its name: as the computer's it would be gone at
    /// Olo's next start.
    pub fn keep(&mut self, opened: &mut KeyboardSettings, now: &KeyboardSettings, theirs: Option<(String, String)>) {
        if self.behind.is_none() {
            self.behind = theirs.map(|theirs| opened.layout_from_computer() && theirs != (opened.layout.clone(), opened.variant.clone()));
        }
        if self.behind == Some(true) && !(now.layout_from_computer() && now.same_layout(opened)) {
            opened.layout_from_computer = Some(false);
        }
    }
}

/// The Keyboard layout menu, its field from `divider` on, and what stands under it.
pub fn row(ui: &mut Ui, told: &Arc<Mutex<Told>>, divider: f32, width: f32) {
    let (row, texts, theirs) = {
        let told = told.lock().unwrap_or_else(|e| e.into_inner());
        let names = names();
        let row = Row::of(&ui.s.keyboard, told.layouts.as_ref(), names.as_deref());
        let texts: Vec<SharedString> = std::iter::once(row.computer.clone()).chain(row.layouts.iter().map(|l| name(names.as_deref(), l))).map(SharedString::from).collect();
        (row, texts, told.layouts.as_ref().map(followed))
    };
    let Row { layouts, chosen, problem, notes, .. } = row;
    let others = Menu::new("other-layouts").item(words::tr("Other Layouts…"), "other-layouts");
    let told = told.clone();
    let selected = chosen.map_or(0, |i| i + 1);
    let set = Rc::new(move |s: &mut Settings, i: usize| choose(s, i.checked_sub(1).and_then(|i| layouts.get(i).cloned()), theirs.clone()));
    let probe = set.clone();
    ui.probe(move |s| probe(s, selected));
    // (The layout in use may be ticked though nobody chose it: choosing it
    // keeps it.)
    let field = MenuField::new("layout", texts, selected).label(LABEL).divider(divider).width(width).parted([1]).notify_reselect(true);
    let field = field.actions(others, move |_, _| dialog::open(told.clone())).enabled(ui.enabled());
    ui.add(field.on_change(move |i: &usize, _| send(|s| set(s, *i))));
    let said = |text: String| StringView::new(text).size(style::DETAIL_SIZE).wrap(true);
    let under: Vec<_> = problem.map(|text| said(text).color(error_ink())).into_iter().chain(notes.into_iter().map(|text| said(text).dim(true))).collect();
    if !under.is_empty() {
        ui.add(div().mt(px(UNDER - m::SPACING)).w(px(width)).pl(px(divider)).flex().flex_col().children(under));
    }
}

/// How far under the field what is said of it stands.
const UNDER: f32 = 4.0;

/// The computer's layouts for the layout lint, and for a look headless: the
/// tab with every note it can have at once.
pub fn demo() -> KeyboardLayouts {
    let layout = |layout: &str, variant: &str| ComputerLayout { layout: layout.into(), variant: variant.into(), loads: true, latin: true };
    KeyboardLayouts { set: ours(), in_use: ours(), computer: vec![layout("us", ""), layout("de", ""), layout("fr", "bepo")], login: vec![layout("us", "dvorak")] }
}

/// A few of xkb's layouts, the same on every computer that runs the tests.
pub fn made_up() -> Vec<Entry> {
    let entry = |layout: &str, variant: &str, name: &str, country: &str, language: &str, rare| Entry {
        layout: layout.into(),
        variant: variant.into(),
        name: name.into(),
        english: name.into(),
        rare,
        countries: vec![country.into()],
        languages: vec![language.into()],
    };
    // (It types German too.)
    let intl = Entry { languages: vec!["eng".into(), "deu".into()], ..entry("us", "altgr-intl", "English (intl.)", "US", "eng", false) };
    vec![
        intl,
        entry("us", "", "English (US)", "US", "eng", false),
        entry("us", "dvorak", "English (Dvorak)", "US", "eng", false),
        entry("us", "dvp", "English (programmer Dvorak)", "US", "eng", false),
        entry("us", "dvorak-mac", "English (Dvorak, Macintosh)", "US", "eng", true),
        entry("au", "", "English (Australia)", "AU", "eng", false),
        entry("gb", "", "English (UK)", "GB", "eng", false),
        entry("gb", "dvorak", "English (UK, Dvorak)", "GB", "eng", false),
        entry("at", "", "German (Austria)", "AT", "deu", false),
        entry("de", "", "German", "DE", "deu", false),
        entry("de", "dvorak", "German (Dvorak)", "DE", "deu", false),
        entry("de", "mac_nodeadkeys", "German (Macintosh, no dead keys)", "DE", "deu", false),
        entry("fr", "", "French", "FR", "fra", false),
        entry("fr", "bepo", "French (BEPO)", "FR", "fra", false),
        entry("fr", "oss", "French (alt.)", "FR", "fra", false),
        entry("ru", "", "Russian", "RU", "rus", false),
        entry("tr", "", "Turkish", "TR", "tur", false),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the menu's first choice and the notes under it say of a
    /// computer's layouts: which one Olo uses, and why it isn't another.
    #[test]
    fn the_row_says_what_olo_does_with_the_computers_layouts() {
        let names = made_up();
        let layout = |layout: &str, loads, latin| ComputerLayout { layout: layout.into(), variant: String::new(), loads, latin };
        let (us, german, french) = (|| layout("us", true, true), || layout("de", true, true), || layout("fr", true, true));
        let (russian, unknown) = (|| layout("ru", true, false), || layout("xx", false, false));
        let row = |follows: bool, set: &str, in_use: &str, computer: Vec<ComputerLayout>, login: Vec<ComputerLayout>| {
            let keyboard = KeyboardSettings { layout: set.into(), layout_from_computer: Some(follows), ..Default::default() };
            let named = |layout: &str| (layout.to_owned(), String::new());
            Row::of(&keyboard, Some(&KeyboardLayouts { set: named(set), in_use: named(in_use), computer, login }), Some(&names))
        };

        let one = row(true, "de", "de", vec![german()], vec![german()]);
        assert_eq!((one.computer.as_str(), one.chosen, one.problem, one.notes), ("This Computer: German", None, None, vec![]));

        let several = row(true, "de", "de", vec![german(), french(), russian()], vec![german()]);
        assert_eq!(several.notes, ["This computer also lists French and Russian. To use another layout, choose it above."]);

        let none = row(true, "us", "us", vec![russian()], vec![russian()]);
        assert_eq!(none.computer, "This Computer: English (US)");
        assert_eq!(none.notes, ["This computer lists Russian, which doesn’t type A to Z. Olo is using English (US)."]);
        // English (US) couldn't be loaded over German, which is in use still.
        let kept = row(true, "us", "de", vec![russian()], vec![russian()]);
        assert_eq!((kept.problem.as_deref(), kept.notes), (Some("Couldn’t load English (US). Olo is using German."), vec!["The login screen uses this computer’s layout, English (US).".to_owned()]));
        // Others can be chosen instead of one that couldn't.
        let instead = row(true, "de", "us", vec![german(), french()], vec![us()]);
        assert_eq!((instead.problem.is_some(), instead.notes), (true, vec!["This computer also lists French. To use another layout, choose it above.".to_owned()]));

        // One of the person's own that isn't in the short list goes over it.
        let named = row(false, "tr", "tr", vec![german()], vec![german()]);
        assert_eq!((named.chosen, named.layouts[0].0.as_str()), (Some(0), "tr"));
        assert_eq!(named.notes, ["The login screen uses this computer’s layout, German."]);

        // The computer's was changed while Olo used the one it had: that one
        // is ticked by its name, and the new one is there to choose.
        let behind = row(true, "us", "us", vec![german(), french()], vec![german()]);
        assert_eq!((behind.computer.as_str(), behind.chosen.map(|i| behind.layouts[i].0.as_str())), ("This Computer: German", Some("us")));
        assert_eq!(behind.notes, ["This computer’s layout is now German. Olo uses it the next time it starts. To use it now, choose it above."]);
        let mut settings = Settings::default();
        choose(&mut settings, None, Some(("de".into(), String::new())));
        assert_eq!((settings.keyboard.layout.as_str(), settings.keyboard.layout_from_computer), ("de", Some(true)));

        let broken = row(true, "us", "us", vec![unknown(), us()], vec![us()]);
        assert_eq!((broken.computer.as_str(), broken.problem.as_deref()), ("This Computer: xx", Some("Couldn’t load xx. Olo is using English (US).")));
        let chosen = row(false, "xx", "de", vec![german()], vec![german()]);
        assert_eq!(chosen.problem.as_deref(), Some("Couldn’t load xx. Olo is using German."));
        // It loads by now, and Olo hasn't been asked again.
        let refused = row(true, "de", "us", vec![german()], vec![german()]);
        assert_eq!((refused.computer.as_str(), refused.problem.as_deref()), ("This Computer: German", Some("Couldn’t load German. Olo is using English (US).")));
    }

    /// Choosing the layout there is asks app_server to load it again, by its
    /// name or as the computer's: nothing was sent, and only another layout
    /// and back did it.
    #[test]
    fn the_layout_there_is_can_be_chosen_again() {
        let settings = Settings { keyboard: KeyboardSettings { layout: "de".into(), layout_from_computer: Some(false), ..Default::default() }, ..Default::default() };
        let (tx, sent) = std::sync::mpsc::channel();
        let mut prefs = crate::Prefs { settings: Some(settings), server: crate::server::Server::told_to(tx), ..crate::lint::fresh_prefs() };
        let german = || ("de".to_owned(), String::new());
        for (chosen, theirs) in [(Some(german()), None), (None, Some(german())), (None, Some(german()))] {
            prefs.choose_layout(LABEL, |s| choose(s, chosen, theirs));
        }
        drop(prefs);
        let sent: Vec<_> = sent.iter().map(|s| s.map(|s| (s.keyboard.layout, s.keyboard.layout_from_computer))).collect();
        assert_eq!(sent, [None, Some(("de".into(), Some(true))), None]);
    }

    /// A shortcut recorded on a German keyboard waits for German to load. It
    /// doesn't once it is recorded again, on the same keys too, right away or
    /// after others. Undo, Revert and Defaults, which leaves the saved
    /// profiles, have it wait again: German's ß was - in Preferences for good.
    #[test]
    fn a_shortcut_put_back_waits_for_its_layout_again() {
        let shortcuts = [("overview".to_owned(), vec!["Cmd+Minus".to_owned()])].into();
        let mine = olo_protocol::KeyboardProfile { name: "Mine".into(), shortcuts, ..Default::default() };
        let waits = Some(vec![olo_protocol::Recorded { layout: "de".into(), variant: String::new(), profile: "Mine".into(), shortcut: "overview".into(), keys: "Cmd+Minus".into() }]);
        let keyboard = KeyboardSettings { layout: "us".into(), profile: mine.clone(), profiles: vec![mine], recorded_on: waits.clone(), ..Default::default() };
        let opened = Settings { keyboard, ..Default::default() };
        let (tx, sent) = std::sync::mpsc::channel();
        let mut prefs = crate::Prefs { settings: Some(opened.clone()), server: crate::server::Server::told_to(tx), ..crate::lint::fresh_prefs() };
        let record = |prefs: &mut crate::Prefs, text: &str| prefs.edit_as("", "Shortcut", |s| drop(s.keyboard.record("overview", text.parse().ok())));
        record(&mut prefs, "Cmd+Minus");
        prefs.undo_redo(false);
        record(&mut prefs, "Cmd+J");
        record(&mut prefs, "Cmd+Minus");
        prefs.undo_redo(false);
        prefs.undo_redo(false);
        record(&mut prefs, "Cmd+J");
        prefs.edit_as("", "Revert", |s| crate::panel::Panel::Keyboard.reset(s, &opened));
        prefs.edit_as("", "Defaults", |s| crate::panel::Panel::Keyboard.reset(s, &Settings::default()));
        drop(prefs);
        let sent: Vec<_> = sent.iter().map(|s| s.unwrap().keyboard.recorded_on).collect();
        let none = || Some(vec![]);
        assert_eq!(sent, [none(), waits.clone(), none(), none(), none(), waits.clone(), none(), waits.clone(), waits]);
    }

    /// A profile saved under another's name takes its place: what waits in it
    /// is what waited in the one it was, though both have the same keys. Once
    /// Revert has the other back, that waits for what it did.
    #[test]
    fn a_profile_saved_over_another_waits_for_its_own_layout() {
        let profile = |name: &str| olo_protocol::KeyboardProfile { name: name.into(), shortcuts: [("app.back".to_owned(), vec!["Cmd+BracketLeft".to_owned()])].into(), ..Default::default() };
        let waits = |names: &[&str]| {
            let one = |name: &&str| olo_protocol::Recorded { layout: "de".into(), variant: String::new(), profile: name.to_string(), shortcut: "app.back".into(), keys: "Cmd+BracketLeft".into() };
            Some(names.iter().map(one).collect::<Vec<_>>())
        };
        for (waiting, then) in [("One", &["One", "Other"][..]), ("Other", &[])] {
            let keyboard = KeyboardSettings { layout: "us".into(), profile: profile("One"), profiles: vec![profile("One"), profile("Other")], recorded_on: waits(&[waiting]), ..Default::default() };
            let opened = Settings { keyboard, ..Default::default() };
            let (tx, sent) = std::sync::mpsc::channel();
            let mut prefs = crate::Prefs { settings: Some(opened.clone()), server: crate::server::Server::told_to(tx), ..crate::lint::fresh_prefs() };
            prefs.edit_as("", "Save Profile", |s| s.keyboard.save_profile_as("Other"));
            prefs.edit_as("", "Revert", |s| crate::panel::Panel::Keyboard.reset(s, &opened));
            drop(prefs);
            let sent: Vec<_> = sent.iter().map(|s| s.unwrap().keyboard.recorded_on).collect();
            assert_eq!(sent, [waits(then), waits(&[waiting])], "{waiting} waits");
        }
    }
}

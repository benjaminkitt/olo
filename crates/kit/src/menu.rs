//! BeOS menus: a [`Menu`] of items (commands, separators, submenus),
//! shown as a popup over a window ([`popup`], [`context_menu`]): a
//! Wayland popup, so it can reach past the window's edge, which the
//! compositor keeps on screen (flipped or slid). It's a window on the
//! looper of the window it opened over, so what's chosen is handed over
//! at once. Drawn as BeOS drew them: the menu colour in a dark outline
//! with a light inner edge on top and left, the item under the pointer
//! or chosen from the keyboard in the selection colours, check marks,
//! separators as a groove, a triangle for a submenu, which opens beside
//! its item. ↑ ↓ choose, → opens a submenu, ← and Escape close a level,
//! Enter or Space takes the item; a release over an item takes it.
//! Agents read each item (`MenuItem`, with whether it's checked or can
//! be chosen). One taller than its display scrolls, with an arrow at
//! each end there's more past (the pointer resting there scrolls it),
//! the wheel and the keys.
//!
//! What's chosen is a command by name, as BeOS's menu items carried a
//! message's `what`: the same names the command palette and agents
//! choose by. It goes to a handler on the window's looper; a window's
//! own view takes it in `View::command` ([`on_command`]).

use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use olo_interface::{
    Bounds, ContentMask, Corner, Cx, Element, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, LocalWindow, MouseButton, MouseMoveEvent, MouseUpEvent, NodeRef, Painter,
    ParentElement as _, PathBuilder, Pixels, Point, ScrollWheelEvent, SharedString, Styled as _, TimerId, View, WindowCx, WindowId, WindowKind, WindowSpec, canvas, div, point, px, size,
};

use olo_kit_base::list::TypeSelect;

use crate::{
    agent,
    keys::{self, Shortcut},
    style, theme,
};

pub use crate::style::check_mark;

pub const ITEM_HEIGHT: f32 = 20.0;
const SEPARATOR_HEIGHT: f32 = 10.0;
/// Where an item's label begins, from its left: past the check column,
/// whose mark stands midway between the frame's inner line and the label
/// ([`CHECK_MIDDLE`]), about five points clear of each (both looks at
/// the menus, 2026-11-27 and 28: "Give the checkmark column slightly
/// more breathing room (~4–5pt on each side of ✓)"; "Move it to an 8pt
/// inset at about 8pt tall").
const ITEM_LEFT: f32 = 21.0;
/// The check column's middle, from an item's left: halfway between the
/// frame's inner line (a line in from the item's left) and the label.
const CHECK_MIDDLE: f32 = (1.0 + ITEM_LEFT) / 2.0;
const ITEM_RIGHT: f32 = 14.0;
const SHORTCUT_GAP: f32 = 28.0;
const POPUP_BORDER: f32 = 1.0;
/// How far left of a field a menu of plain items opens over it
/// ([`popup_over`]: its check column left of the field's words).
pub(crate) const POPUP_REACH: f32 = POPUP_BORDER + ITEM_LEFT - olo_kit_base::metrics::TEXT_INSET;
/// How much of the shine a dark menu's right and bottom inner edge has
/// (its top and left have all of it): 1.5 to 1 against the menu's own
/// ground where the near edge is 1.7 to 1. (At 0.6, 1.4 to 1, Gemini 4
/// Neon found it "too faint to separate the menu cleanly"; Opus 5.5,
/// "don't dim the far edge further".)
const FAR_EDGE: f32 = 0.8;
/// The room above a menu's first item and under its last: a separator's
/// half and a point, so a group at either end of a menu is as far from
/// the frame's inner line as one is from a separator (its capitals'
/// tops under a separator or the top, its baseline over one or the
/// foot). At 4, the first and last groups sat tighter than the rest
/// ("`Quit` sits closer to the bottom menu border than `About …` sits to
/// the top border"; "it sits visibly above vertical centre in its top
/// compartment": Gemini 4 Neon's looks, 2026-11-26 and 27).
const POPUP_PAD: f32 = SEPARATOR_HEIGHT / 2.0 + 1.0;
/// How far an item's label stands above its row's middle: centred by its
/// capitals, a label's lowercase and descenders sat low in the selection
/// bar, and a separator looked nearer the row above it than the one
/// under it ("Shift menu item text baselines upward by about 1.5–2px (at
/// 1x) so the text sits visually centered inside the hover highlight
/// bar"; "every etched separator sits visibly closer to the baseline of
/// the row above it than to the cap-top of the row below it": Gemini 4
/// Neon's looks at the menus, 2026-11-27 and 28). Its check mark, icon,
/// keys and submenu triangle stand on the label's line with it.
const LABEL_LIFT: f32 = 1.0;
const MIN_WIDTH: f32 = 120.0;
/// A menu taller than its display: kept this far from the display's top
/// and bottom, with a scroll arrow this tall at each end there's more
/// past, which scrolls it this fast while the pointer rests on it.
const SCREEN_MARGIN: f32 = 24.0;
const ARROW_HEIGHT: f32 = 16.0;
const ARROW_SPEED: f32 = 480.0;
/// Item icons, and the room between one and its label.
pub(crate) const ICON_SIZE: f32 = 16.0;
pub(crate) const ICON_GAP: f32 = olo_kit_base::metrics::MARK_GAP;

/// Where a popup's item icons go (their left edge, if the menu has any)
/// and where the labels start, from the item's left. Check marks keep
/// their column in front of the icons when the menu has both.
fn columns(menu: &Menu) -> (Option<f32>, f32) {
    if !menu.has_icons() {
        return (None, ITEM_LEFT);
    }
    let checks = menu.items.iter().any(|item| matches!(item, MenuItem::Action(a) if a.checked));
    let icon = if checks { ITEM_LEFT } else { 6.0 };
    (Some(icon), icon + ICON_SIZE + ICON_GAP)
}

/// An item's icon in its column (the generic application's if there's
/// no such icon), faded when it can't be chosen: centred on `middle`, its
/// label's capitals' middle.
fn item_icon(g: &mut Painter, row: Bounds<Pixels>, middle: Pixels, left: f32, name: &str, enabled: bool) {
    let r = style::snap_centred(g, point(row.left() + px(left + ICON_SIZE / 2.0), middle), ICON_SIZE, ICON_SIZE);
    g.with_element_opacity(Some(if enabled { 1.0 } else { 110.0 / 255.0 }), |g| {
        if !crate::icons::paint(g, r, name) {
            crate::icons::paint(g, r, "application");
        }
    });
}

/// A menu: its title (a menu bar's, a submenu's item) and items.
///
/// Its words are [`SharedString`]s: a window says its menus at every
/// body (as it says everything it shows), and most of their words are
/// fixed (`"Copy"`, `"copy"`), kept as they're given rather than copied
/// each time; words made as it goes (a file's name) are shared, so a
/// menu handed on (to a popup, to agents) copies none of them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Menu {
    pub title: SharedString,
    pub items: Vec<MenuItem>,
    /// Drawn beside the title where this is a submenu (an icon name).
    pub icon: Option<SharedString>,
    /// Where this is a submenu, what its row says at its right, quiet,
    /// before its triangle ([`Menu::detail`]): why it can't be opened.
    pub detail: Option<SharedString>,
    opener: Option<Opener>,
    command_profile: Option<&'static str>,
    /// When requested, the lines of each note, laid out once as the menu opens.
    note_lines: Option<Vec<Vec<SharedString>>>,
    pub(crate) disabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Opener {
    command: &'static str,
    label: SharedString,
    keys: Option<SharedString>,
    shortcut: Option<Shortcut>,
    extra_control: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuItem {
    Action(Action),
    Separator,
    Submenu(Menu),
}

/// What in `menu` (a bar's menu, or a popup) isn't as Olo's menus are
/// grouped (HACKING, "Menus in groups"), a line each: in a submenu named
/// for a verb, an item or a submenu that says the verb again before
/// where it goes or what with ("Move ▸ Move to Workspace 2", "Show ▸
/// Show on TV": the verb is the menu's). The verb itself, or the
/// verb and how ("Zoom ▸ Zoom Vertically"), is as it should be. By the
/// words as the app wrote them, in English: in another language a
/// submenu's title is that language's, and nothing is found.
pub fn review_groups(menu: &Menu) -> Vec<String> {
    const WHERE: &[&str] = &["to", "on", "in", "into", "onto", "with", "from"];
    fn walk(menu: &Menu, group: bool, found: &mut Vec<String>) {
        for item in &menu.items {
            let (said, sub) = match item {
                MenuItem::Action(a) => (if a.english.is_empty() { &a.label } else { &a.english }, None),
                MenuItem::Submenu(s) => (&s.title, Some(s)),
                MenuItem::Separator => continue,
            };
            if group
                && let Some(rest) = said.strip_prefix(menu.title.as_ref()).and_then(|r| r.strip_prefix(' '))
                && let Some((first, what)) = rest.split_once(' ')
                && WHERE.contains(&first.to_lowercase().as_str())
            {
                found.push(format!("{} ▸ {said}: the verb is the menu’s, say “{what}”", menu.title));
            }
            if let Some(s) = sub {
                walk(s, true, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(menu, false, &mut found);
    found
}

/// Horizontal indent per nesting level for hierarchical tree items ([`Menu::tree`]).
const TREE_INDENT: f32 = 14.0;
const TREE_LEVELS: usize = 6;

/// Semantic colour tone for a menu item's right-aligned status detail ([`Menu::detail_status`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DetailTone {
    #[default]
    Secondary,
    Muted,
    Warning,
    Error,
}

/// Right-aligned secondary metadata on a [`Menu`] item, optionally highlighting a trailing status word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailText {
    pub prefix: SharedString,
    pub status: Option<(SharedString, DetailTone)>,
}

impl DetailText {
    /// The drawn columns have a gap, even when the prefix ends in a letter.
    fn words(&self) -> SharedString {
        let Some((status, _)) = &self.status else { return self.prefix.clone() };
        match (self.prefix.trim_end(), status.trim_start()) {
            ("", _) => status.clone(),
            (_, "") => self.prefix.clone(),
            (prefix, status) => format!("{prefix} {status}").into(),
        }
    }
}

/// Tree branch geometry for a hierarchical [`Menu`] item ([`Menu::tree`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeBranch {
    /// Nesting depth (`1` = direct child of the parent item above it).
    pub depth: usize,
    /// True when this item is the last sibling at its depth (`└─` instead of `├─`).
    pub is_last: bool,
    /// For each ancestor level `0..depth - 1`, true if that ancestor has more siblings below (`│`).
    pub guides: [bool; TREE_LEVELS - 1],
}

impl TreeBranch {
    fn indent(&self) -> f32 {
        self.depth.clamp(1, TREE_LEVELS) as f32 * TREE_INDENT
    }

    fn guide_offsets(&self) -> impl Iterator<Item = f32> + '_ {
        self.guides.iter().take(self.depth.saturating_sub(1)).enumerate().filter_map(|(i, &more)| more.then_some(i as f32 * TREE_INDENT + 4.0))
    }
}

/// A command in a menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Action {
    /// Its words, in the person's language.
    pub label: SharedString,
    /// Its words as the app wrote them, in English: what the menus'
    /// check reads (`app_menu`), a command's name being the code's.
    pub english: SharedString,
    pub command: SharedString,
    /// What an open popup sends when this item is chosen. Shortcuts and command
    /// listings use `command`.
    pub popup_command: Option<SharedString>,
    /// The profile entry to use when two commands share a shortcut.
    pub keyed_as: Option<&'static str>,
    pub enabled: bool,
    /// An informational row, readable without being a command.
    pub informational: bool,
    /// A heading over the items after it ([`Menu::heading`]): drawn and
    /// skipped as a note is, and a heading to agents.
    pub heading: bool,
    /// Choosing it leaves its menu open, where the menu was opened to
    /// stay ([`Menu::stays`]): a check turned on or off.
    pub stays: bool,
    pub checked: bool,
    /// Its keys as the app presses them (the command key is Ctrl):
    /// apps give the Mac's ([`Menu::key`]), [`resolve`] the profile's.
    pub shortcut: Option<Shortcut>,
    /// A separate Control as well as the command key, such as ⌃⌘F.
    pub extra_control: bool,
    /// Its keys as shown ("⌘C", "Ctrl+C"): the shortcut's, or keys the
    /// window doesn't take itself (a desktop shortcut, a chord).
    pub keys: Option<SharedString>,
    /// Quiet right-aligned secondary metadata (e.g. subagent harness & live state).
    pub detail: Option<DetailText>,
    /// Optional hierarchical tree branch geometry painted with pixel-snapped BeOS guides.
    pub tree: Option<TreeBranch>,
    /// Drawn at its left (an icon name, as for `icons::paint`). A menu
    /// with any gives them all a column, between the check marks and the
    /// labels.
    pub icon: Option<SharedString>,
    /// Kept separate so sorting and type-ahead use the name alone.
    pub window_emoji: Option<SharedString>,
    /// A colour it stands for, drawn as a swatch in the icons' column (a
    /// Color menu's choices).
    pub swatch: Option<Hsla>,
    /// The swatch's colour by name, which agents read as the row's value
    /// ([`Menu::swatch_named`]): a project's accent colour beside its name.
    pub swatch_name: Option<SharedString>,
    /// It stands for a minimized window, in a list of windows: a hollow
    /// diamond where the check mark goes, as a Mac's Window menu shows
    /// one. It can still be chosen (to bring it back), so its label is
    /// as any that can (lighter, it was a third grey beside a note's and
    /// a dimmed item's: Opus's look, 2026-11-28).
    pub minimized: bool,
}

impl Action {
    fn popup_command(&self) -> &SharedString {
        self.popup_command.as_ref().unwrap_or(&self.command)
    }
}

impl Menu {
    pub fn new(title: impl Into<SharedString>) -> Menu {
        Menu { title: crate::words::ellipsis(crate::words::of(title)), ..Menu::default() }
    }

    /// For a standalone popup, choose the native app whose shortcuts
    /// [`resolve`] should use. For a bar, use [`with_command_profile`].
    pub fn set_command_profile(&mut self, owner: &'static str) {
        self.command_profile = Some(owner);
    }

    /// Give the submenu itself a command. Handle it with
    /// [`open_submenu`] to show its choices without choosing one.
    pub fn open_with(mut self, label: &'static str, command: &'static str) -> Self {
        self.opener = Some(Opener { command, label: crate::words::of(label), keys: None, shortcut: None, extra_control: false });
        self
    }

    pub(crate) fn opening(&self, command: &str) -> Option<(&SharedString, bool)> {
        self.opener.as_ref().filter(|o| o.command == command).map(|o| (&o.label, self.any_enabled()))
    }

    /// The last item's (an action's or a submenu's) icon.
    pub fn icon(mut self, name: impl Into<SharedString>) -> Menu {
        match self.items.last_mut() {
            Some(MenuItem::Action(a)) => a.icon = Some(name.into()),
            Some(MenuItem::Submenu(m)) => m.icon = Some(name.into()),
            _ => {}
        }
        self
    }

    /// Whether any item has an icon, so the popup has an icon column.
    pub fn has_icons(&self) -> bool {
        self.items.iter().any(|item| match item {
            MenuItem::Action(a) => a.icon.is_some() || a.swatch.is_some(),
            MenuItem::Submenu(m) => m.icon.is_some(),
            MenuItem::Separator => false,
        })
    }

    /// Adds a command.
    /// Adds a command. (Its words written with three full stops at their
    /// end are shown with the one ellipsis: `words::ellipsis`.)
    pub fn item(mut self, label: impl Into<SharedString>, command: impl Into<SharedString>) -> Menu {
        let written: SharedString = label.into();
        let label = crate::words::ellipsis(crate::words::of(written.clone()));
        self.items.push(MenuItem::Action(Action { label, english: crate::words::ellipsis(written), command: command.into(), enabled: true, ..Default::default() }));
        self
    }

    /// A status line in the popup, skipped by keyboard and pointer
    /// selection: in the detail size and the secondary text's grey, so
    /// it reads as said, not as an item that can't be chosen now.
    pub fn note(mut self, label: impl Into<SharedString>) -> Menu {
        let english = label.into();
        self.items.push(MenuItem::Action(Action { label: crate::words::of(english.clone()), english, informational: true, ..Default::default() }));
        self
    }

    /// Let the commands set the width. Each note wraps in that space
    /// and stays one label in the agent tree. Headings keep their width.
    pub fn wrap_notes(mut self) -> Menu {
        self.note_lines = Some(Vec::new());
        self
    }

    fn fit_notes(&mut self, width: f32) {
        let room = width - 2.0 * POPUP_BORDER - columns(self).1 - ITEM_RIGHT;
        let font = style::ui_font(FontWeight::NORMAL);
        let mut lines = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let mut note = Vec::new();
            if let MenuItem::Action(a) = item
                && a.informational
                && !a.heading
            {
                for row in crate::widgets::views::paragraph_rows(&a.label, style::DETAIL_SIZE, &font, room) {
                    note.push(SharedString::from(a.label[row].trim().to_owned()));
                }
            }
            lines.push(note);
        }
        self.note_lines = Some(lines);
    }

    fn lines_at(&self, i: usize) -> &[SharedString] {
        self.note_lines.as_ref().and_then(|lines| lines.get(i)).map_or(&[], Vec::as_slice)
    }

    /// Count each line separately at a scroll arrow, so a long note
    /// can pass under it one line at a time.
    fn rows(&self) -> impl DoubleEndedIterator<Item = &MenuItem> {
        self.items.iter().enumerate().flat_map(|(i, item)| std::iter::repeat_n(item, self.lines_at(i).len().max(1)))
    }

    /// A heading over the items after it, until the next heading or
    /// line: drawn and skipped as a [`Menu::note`] is, and a heading to
    /// agents (each host over its projects, in Agent Armada's location
    /// field).
    pub fn heading(mut self, label: impl Into<SharedString>) -> Menu {
        let english = label.into();
        self.items.push(MenuItem::Action(Action { label: crate::words::of(english.clone()), english, informational: true, heading: true, ..Default::default() }));
        self
    }

    pub fn separator(mut self) -> Menu {
        self.items.push(MenuItem::Separator);
        self
    }

    /// As it's shown: no separator at either end or two together (as left
    /// where items a menu has only sometimes aren't there).
    fn tidied(mut self) -> Menu {
        let mut items = Vec::with_capacity(self.items.len());
        for item in self.items {
            if matches!(item, MenuItem::Separator) && matches!(items.last(), None | Some(MenuItem::Separator)) {
                continue;
            }
            items.push(item);
        }
        if matches!(items.last(), Some(MenuItem::Separator)) {
            items.pop();
        }
        self.items = items;
        self
    }

    pub fn submenu(mut self, menu: Menu) -> Menu {
        self.items.push(MenuItem::Submenu(menu));
        self
    }

    /// Move to Agent Screen ▸ (titled `title`): each agent screen running,
    /// by the name the person gave it, then New Agent Screen; commands
    /// `prefix` and the screen's name (`olo_kit_base::moving`'s
    /// `SCREEN_COMMAND`, `NEW_SCREEN_COMMAND` with no prefix of its own).
    /// The program keeps running as it goes (`olo-screen take`).
    pub fn agent_screens(title: impl Into<SharedString>, screens: &[olo_kit_base::moving::RunningScreen], prefix: &str) -> Menu {
        let mut m = Menu::new(title);
        for s in screens {
            m = m.item(s.label.clone(), format!("{prefix}{}{}", olo_kit_base::moving::SCREEN_COMMAND, s.name));
        }
        if !screens.is_empty() {
            m = m.separator();
        }
        m.item("New Agent Screen", format!("{prefix}{}", olo_kit_base::moving::NEW_SCREEN_COMMAND))
    }

    /// Show on TV ▸ or Play On ▸ (titled `title`): each AirPlay receiver
    /// paired with and Chromecast added, by name
    /// (`olo_protocol::airplay::paired`: a small file, no network asked;
    /// `Paired::label` tells those of one name apart), then Add a
    /// Receiver… for another (greyed "No Receivers Added" above it when
    /// there are none): what one goes to the receivers' panel from here
    /// to do, said as that. (It
    /// said "AirPlay Settings…": a second settings item in the bars of
    /// the apps that have this menu, whose one way to settings is their
    /// Preferences…, `Menu::app_items`.) Commands are `prefix` and
    /// `airplay::MENU_COMMAND` with the receiver's key, or
    /// `airplay::SETTINGS_COMMAND`, as `airplay::menu_command` reads
    /// them; the app runs `show_on` or `play_on` with the key, or
    /// `open_settings`.
    pub fn airplay(title: impl Into<SharedString>, paired: &[olo_protocol::airplay::Paired], prefix: &str) -> Menu {
        use olo_protocol::airplay::{MENU_COMMAND, SETTINGS_COMMAND};
        let mut m = Menu::new(title);
        if paired.is_empty() {
            m = m.item("No Receivers Added", "none").enabled(false);
        }
        for p in paired {
            m = m.item(p.label(paired), format!("{prefix}{MENU_COMMAND}{}", p.key()));
        }
        m.separator().item("Add a Receiver…", format!("{prefix}{SETTINGS_COMMAND}"))
    }

    /// Move to Window ▸ (titled `title`): every tabbed app's tab, and tab
    /// group, offers its app's other windows by their titles, in
    /// alphabetical order, each item's command what `others` gives with
    /// it; with none, "No Other Windows", greyed. Moved there, the tab (or
    /// the group's tabs) goes in after the window's own and shows; a
    /// window whose last tab went closes (Ben, 2026-11-08: "a pattern and
    /// works for all tabbed olo apps … if that leaves no more tabs in the
    /// origin window then that window should close"). Terminal's tabs and
    /// tab groups, and a window's own tab (the window menu: into that
    /// window's group) use it.
    pub fn move_to_window(title: impl Into<SharedString>, others: impl IntoIterator<Item = (String, String)>) -> Menu {
        let mut others: Vec<(String, String)> = others.into_iter().collect();
        others.sort_by(|a, b| olo_kit_base::files::natural_cmp(&a.0, &b.0));
        let mut m = Menu::new(title);
        if others.is_empty() {
            return m.item("No Other Windows", "none").enabled(false);
        }
        for (label, command) in others {
            m = m.item(label, command);
        }
        m
    }

    /// Show the window's emoji beside the last command's label, after any app icon.
    pub fn window_emoji(mut self, sequence: impl Into<SharedString>) -> Self {
        if let Some(MenuItem::Action(action)) = self.items.last_mut() {
            let sequence = sequence.into();
            action.window_emoji = (!sequence.is_empty()).then_some(sequence);
        }
        self
    }

    /// Its items in alphabetical order by what they say (natural order,
    /// case aside: "Item 2" before "item 10"), each run between
    /// separators on its own, and its submenus' the same, all the way
    /// down (a list of apps, of panels).
    pub fn sorted(mut self) -> Menu {
        fn label(item: &MenuItem) -> &str {
            match item {
                MenuItem::Action(a) => &a.label,
                MenuItem::Submenu(m) => &m.title,
                MenuItem::Separator => "",
            }
        }
        for item in &mut self.items {
            if let MenuItem::Submenu(m) = item {
                *m = std::mem::replace(m, Menu::new("")).sorted();
            }
        }
        for run in self.items.split_mut(|i| matches!(i, MenuItem::Separator)) {
            run.sort_by(|a, b| olo_kit_base::files::natural_cmp(label(a), label(b)));
        }
        self
    }

    /// The last item's colour, shown as a swatch (see [`Action::swatch`]).
    pub fn swatch(mut self, color: Hsla) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.swatch = Some(color);
        }
        self
    }

    /// The last item's colour, shown as a swatch, and its name, which
    /// agents read as the row's value: for a row named for something
    /// else that has a colour (a project's row in Agent Armada's location
    /// field, its chip the project's accent colour).
    pub fn swatch_named(mut self, color: Hsla, name: impl Into<SharedString>) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.swatch = Some(color);
            a.swatch_name = Some(name.into());
        }
        self
    }

    /// Marks the last item a minimized window (see [`Action::minimized`]).
    pub fn minimized(mut self, on: bool) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.minimized = on;
        }
        self
    }

    /// The last item checked or not.
    pub fn checked(mut self, on: bool) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.checked = on;
        }
        self
    }

    /// The last item leaves the menu open when it's chosen, in a menu
    /// opened to stay (a field of several's: `MenuField::many`): a check
    /// a person turns on or off, and then the next. In any other menu it
    /// is chosen as every item is, and the menu closes.
    pub fn stays(mut self) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.stays = true;
        }
        self
    }

    /// The last item's words as the app wrote them, in English, where
    /// its label was made in the person's language already (`tr!`: "Undo
    /// Rename"): what the menus' check reads (`Action::english`).
    pub fn english(mut self, words: impl Into<SharedString>) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.english = words.into();
        }
        self
    }

    /// Enable or disable the last action or submenu.
    pub fn enabled(mut self, on: bool) -> Menu {
        match self.items.last_mut() {
            Some(MenuItem::Action(a)) => a.enabled = on,
            Some(MenuItem::Submenu(m)) => m.disabled = !on,
            _ => {}
        }
        self
    }

    /// Give the last item another command's profile binding. The menu
    /// and the command palette still send this item's own command.
    pub fn keyed_as(mut self, command: &'static str) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.keyed_as = Some(command);
        }
        self
    }

    /// The last item's keys, as shown ("⌘C"), when not a shortcut of
    /// the window's own (a desktop shortcut, a chord).
    pub fn keys(mut self, keys: impl Into<SharedString>) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.keys = Some(keys.into());
        }
        self
    }

    /// Quiet right-aligned secondary metadata on the last item (e.g. live status).
    /// On a submenu's row, before its triangle: why it can't be opened
    /// ("update the host first").
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Menu {
        match self.items.last_mut() {
            Some(MenuItem::Action(a)) => a.detail = Some(DetailText { prefix: detail.into(), status: None }),
            Some(MenuItem::Submenu(m)) => m.detail = Some(detail.into()),
            _ => {}
        }
        self
    }

    /// Quiet right-aligned prefix plus a semantically toned trailing status word
    /// (e.g. `"antigravity · "` in secondary grey + `"Waiting"` in warning orange).
    pub fn detail_status(mut self, prefix: impl Into<SharedString>, status: impl Into<SharedString>, tone: DetailTone) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.detail = Some(DetailText { prefix: prefix.into(), status: Some((status.into(), tone)) });
        }
        self
    }

    /// Marks the last item as a hierarchical tree child painted with crisp
    /// pixel-snapped BeOS tree guides (`depth >= 1`).
    pub fn tree(mut self, depth: usize, is_last: bool, guides: Vec<bool>) -> Menu {
        if depth > 0
            && let Some(MenuItem::Action(a)) = self.items.last_mut()
        {
            // Only the visible ancestors have a vertical guide.
            let mut visible = [false; TREE_LEVELS - 1];
            let n = visible.len().min(guides.len());
            visible[..n].copy_from_slice(&guides[..n]);
            a.tree = Some(TreeBranch { depth, is_last, guides: visible });
        }
        self
    }

    /// The last item pressed with the command key and `key` (as the kit
    /// names it: "w", "f3", "="): ⌘W on a Mac's keys, Ctrl+W on
    /// Windows'; the profile's keys for its command win ([`resolve`]).
    pub fn key(self, key: &str) -> Menu {
        self.shortcut(Shortcut::command(keys::evdev(key)))
    }

    /// With Shift too: ⇧⌘Z.
    pub fn shift_key(self, key: &str) -> Menu {
        self.shortcut(Shortcut::command(keys::evdev(key)).shifted())
    }

    /// Any chord: with Alt, or a key of its own.
    pub fn shortcut(mut self, shortcut: Shortcut) -> Menu {
        if let Some(MenuItem::Action(a)) = self.items.last_mut() {
            a.shortcut = Some(shortcut);
            a.extra_control = false;
        }
        self
    }

    /// The command its keys press, searching submenus too.
    pub fn find_shortcut(&self, k: &olo_interface::Keystroke) -> Option<&str> {
        keys::presses(k).iter().find_map(|press| self.find_press(press, false, true, &mut |_, _, enabled| enabled))
    }

    fn find_press<'a>(&'a self, press: &keys::Press, extra_control: bool, available: bool, choose: &mut impl FnMut(&'a str, Option<&'static str>, bool) -> bool) -> Option<&'a str> {
        let available = available && !self.disabled;
        if !available && !extra_control {
            return None;
        }
        self.items.iter().find_map(|item| match item {
            MenuItem::Action(a) if a.extra_control == extra_control && a.shortcut.is_some_and(|s| press.presses(&s)) && choose(&a.command, a.keyed_as, available && a.enabled) => {
                Some(a.command.as_str())
            }
            MenuItem::Submenu(m) => m
                .opener
                .as_ref()
                .filter(|o| o.extra_control == extra_control && o.shortcut.is_some_and(|s| press.presses(&s)) && choose(o.command, None, available && m.any_enabled()))
                .map(|o| o.command)
                .or_else(|| m.find_press(press, extra_control, available, choose)),
            _ => None,
        })
    }

    /// The item for `command`, searching submenus too.
    pub fn find_action(&self, command: &str) -> Option<&Action> {
        self.items.iter().find_map(|item| match item {
            MenuItem::Action(a) if a.command == command => Some(a),
            MenuItem::Submenu(m) => m.find_action(command),
            _ => None,
        })
    }

    /// Gives every item without keys the keys its command has in `bar`
    /// (the window's menu bar), so a command shows its shortcut in a
    /// context menu too without the app saying it twice.
    pub fn keys_from(&mut self, bar: &[Menu]) {
        for item in &mut self.items {
            match item {
                MenuItem::Action(a) if a.shortcut.is_none() && a.keys.is_none() => {
                    if let Some(b) = bar.iter().find_map(|m| m.find_action(&a.command)) {
                        a.shortcut = b.shortcut;
                        a.extra_control = b.extra_control;
                        a.keys = b.keys.clone();
                    }
                }
                MenuItem::Submenu(m) => m.keys_from(bar),
                _ => {}
            }
        }
    }

    fn contains_opener(&self, command: &str) -> bool {
        !self.disabled && (self.opening(command).is_some_and(|(_, enabled)| enabled) || self.items.iter().any(|item| matches!(item, MenuItem::Submenu(m) if m.contains_opener(command))))
    }

    fn any_enabled(&self) -> bool {
        !self.disabled
            && self.items.iter().any(|i| match i {
                MenuItem::Action(a) => a.enabled,
                MenuItem::Submenu(m) => m.any_enabled(),
                MenuItem::Separator => false,
            })
    }

    /// Dims every item whose command `refused` names, in submenus too, and
    /// a submenu left with nothing to choose.
    pub fn dim(&mut self, refused: &dyn Fn(&str) -> bool) {
        for item in &mut self.items {
            match item {
                MenuItem::Action(a) if refused(a.command.as_str()) => a.enabled = false,
                MenuItem::Submenu(m) => {
                    m.dim(refused);
                    m.disabled = !m.any_enabled();
                }
                _ => {}
            }
        }
    }

    /// Whether any item for `command` is enabled, or None if none names it.
    fn command_enabled(&self, command: &str, parent_enabled: bool) -> Option<bool> {
        let enabled = parent_enabled && !self.disabled;
        let mut found = None;
        for item in &self.items {
            let row = match item {
                MenuItem::Action(a) if !a.informational && a.command == command => Some(enabled && a.enabled),
                MenuItem::Submenu(m) => match m.opening(command) {
                    Some((_, true)) if enabled => Some(true),
                    opener => m.command_enabled(command, enabled).or(opener.map(|_| false)),
                },
                _ => None,
            };
            if row == Some(true) {
                return row;
            }
            found = found.or(row);
        }
        found
    }

    /// Its commands for the command palette, flattened (`agent::set_menus`).
    pub fn entries(&self, app_id: &str) -> olo_kit_base::commands::Menus {
        fn walk(menu: &Menu, parent_enabled: bool, path: &mut Vec<String>, out: &mut Vec<olo_kit_base::commands::Entry>) {
            let enabled = parent_enabled && !menu.disabled;
            path.push(menu.title.to_string());
            for item in &menu.items {
                match item {
                    MenuItem::Action(a) => out.push(olo_kit_base::commands::Entry {
                        path: path.clone(),
                        label: a.label.to_string(),
                        command: a.command.to_string(),
                        keys: a.keys.as_ref().map(|k| k.to_string()),
                        enabled: enabled && a.enabled,
                        checked: a.checked,
                    }),
                    MenuItem::Submenu(m) => {
                        if let Some(o) = &m.opener {
                            out.push(olo_kit_base::commands::Entry {
                                path: path.clone(),
                                label: o.label.to_string(),
                                command: o.command.to_owned(),
                                keys: o.keys.as_ref().map(ToString::to_string),
                                enabled: enabled && m.any_enabled(),
                                checked: false,
                            });
                        }
                        walk(m, enabled, path, out);
                    }
                    MenuItem::Separator => {}
                }
            }
            path.pop();
        }
        let mut entries = Vec::new();
        walk(self, true, &mut Vec::new(), &mut entries);
        olo_kit_base::commands::Menus { app_id: app_id.into(), entries, quit_shortcut: None }
    }
}

/// Use the named app's shortcuts for this bar. A host with several
/// native views calls this when it builds the focused view's menus.
/// For two-step shortcuts, enable local chords at startup with
/// [`keys::use_command_profile`] as well.
pub fn with_command_profile(mut menus: Vec<Menu>, owner: &'static str) -> Vec<Menu> {
    if let Some(first) = menus.first_mut() {
        first.set_command_profile(owner);
    }
    menus
}

pub(crate) fn command_profile(menus: &[Menu]) -> Option<&'static str> {
    menus.first()?.command_profile
}

/// Gives `menus`' items the keys their commands have in the keyboard
/// profile, as the platform writes them; a terminal-style window's
/// (`raw`) as it presses them. Every app's keys (Copy, Close) go to items
/// the app gave keys; the app's own in the profile go to its items
/// whether or not it did. The menu bar does this to its menus.
pub fn resolve(menus: &mut [Menu], raw: bool) {
    fn walk(items: &mut [MenuItem], raw: bool, owner: Option<&'static str>) {
        for item in items {
            match item {
                MenuItem::Action(a) => match olo_kit_base::keys::known_for(owner, crate::app_menu::keyed_as(a.keyed_as.unwrap_or(&a.command)), raw) {
                    // Both steps appear in the label. Only single keys
                    // belong in the bar's ordinary shortcut lookup.
                    Some(known) if known.own || a.keyed_as.is_some() || a.shortcut.is_some() => {
                        a.extra_control = known.extra_control;
                        a.shortcut = known.keys.as_ref().and_then(|(s, _)| *s);
                        a.keys = known.keys.map(|(_, label)| label.into());
                    }
                    Some(_) => {}
                    None => {
                        if let Some(s) = a.shortcut.filter(|_| a.keys.is_none()) {
                            a.keys = Some(s.label().into());
                            if cfg!(debug_assertions) {
                                olo_kit_base::keys::unlisted(&a.command, &s);
                            }
                        }
                    }
                },
                MenuItem::Submenu(m) => {
                    if let Some(o) = &mut m.opener {
                        let known = olo_kit_base::keys::known_for(owner, o.command, raw);
                        o.extra_control = known.as_ref().is_some_and(|binding| binding.extra_control);
                        let keys = known.and_then(|binding| binding.keys);
                        o.shortcut = keys.as_ref().and_then(|(s, _)| *s);
                        o.keys = keys.map(|(_, label)| label.into());
                    }
                    walk(&mut m.items, raw, owner);
                }
                MenuItem::Separator => {}
            }
        }
    }
    let owner = command_profile(menus);
    for m in menus {
        walk(&mut m.items, raw, owner);
    }
}

/// The command `k` presses in `menus`, if any.
pub fn find_shortcut(menus: &[Menu], k: &olo_interface::Keystroke) -> Option<String> {
    keys::presses(k).iter().find_map(|press| menus.iter().find_map(|m| m.find_press(press, false, true, &mut |_, _, enabled| enabled))).map(str::to_owned)
}

/// Keep a disabled command from invoking another binding. In a terminal
/// it must also stay out of the shell.
#[derive(Debug, PartialEq, Eq)]
pub enum TerminalShortcut {
    Command(String),
    DisabledPair,
}

fn window_shortcut(menus: &[Menu], k: &olo_interface::Keystroke, extra_control: bool) -> Option<TerminalShortcut> {
    if extra_control {
        // Look for an explicit combination before trying the ordinary
        // shortcut, even if the combination is in a disabled submenu.
        let mut assigned = false;
        let mut choose = |_: &str, _: Option<&'static str>, enabled: bool| {
            assigned = true;
            enabled
        };
        for press in keys::presses(k) {
            if let Some(command) = menus.iter().find_map(|m| m.find_press(&press, true, true, &mut choose)) {
                return Some(TerminalShortcut::Command(command.to_owned()));
            }
        }
        if assigned {
            return Some(TerminalShortcut::DisabledPair);
        }
        if keys::combined_fallback(k) {
            return None;
        }
    }
    find_shortcut(menus, k).map(TerminalShortcut::Command)
}

fn terminal_press(menus: &[Menu], key: &olo_interface::Keystroke, control: bool, shift: bool) -> Option<TerminalShortcut> {
    for press in keys::presses(key) {
        let mut other = None;
        let mut disabled = false;
        let mut choose = |command: &str, keyed_as: Option<&'static str>, enabled: bool| {
            let name = crate::app_menu::keyed_as(keyed_as.unwrap_or(command));
            let Some((ctrl, shifted)) = olo_kit_base::keys::known(name, true).and_then(|binding| binding.terminal_command) else { return enabled };
            if ctrl != control {
                return false;
            }
            if shifted == shift {
                disabled |= !enabled;
                return enabled;
            }
            // Preserve existing unpaired shortcuts, including ones the
            // person assigned. An exact entry takes precedence even if
            // it is currently disabled.
            if enabled && other.is_none() {
                other = Some(command.to_owned());
            }
            false
        };
        if let Some(command) = menus.iter().find_map(|m| m.find_press(&press, false, true, &mut choose)) {
            return Some(TerminalShortcut::Command(command.to_owned()));
        }
        if let Some(other) = other {
            return Some(if disabled { TerminalShortcut::DisabledPair } else { TerminalShortcut::Command(other) });
        }
    }
    None
}

/// What to do with the command chosen, in the window the menu opened
/// over.
pub type OnChoose = Rc<dyn Fn(&str, &mut WindowCx)>;
/// What to do once a menu has gone, in the window it opened over.
type OnClose = Rc<dyn Fn(&mut WindowCx)>;
/// What to do with an item that [`Menu::stays`], chosen in a menu that
/// stays open ([`popup_hung`]): its command and the menu as it shows, to
/// change (its checks), in the window the menu opened over.
pub(crate) type OnKept = Rc<dyn Fn(&str, &mut Menu, &mut WindowCx)>;

/// Hands a command to the window's own view (`View::command`): what a
/// menu bar and a context menu do with what's chosen unless told
/// otherwise.
pub fn on_command(command: &str, cx: &mut WindowCx) {
    cx.command(command);
}

/// Column spacing between primary detail column (e.g. agent name) and status column.
const DETAIL_COL_GAP: f32 = 12.0;
/// Minimum gutter between longest menu item label and detail columns.
const DETAIL_LABEL_GAP: f32 = 24.0;

/// Maximum widths `(prefix_col_w, status_col_w)` across all [`DetailText`] rows in `menu`,
/// so agent names and states align vertically into two crisp left-aligned columns.
fn detail_columns(menu: &Menu) -> (f32, f32) {
    let font = style::ui_font(FontWeight::NORMAL);
    let (mut pref_w, mut stat_w) = (0.0f32, 0.0f32);
    for item in &menu.items {
        if let MenuItem::Action(a) = item
            && let Some(detail) = a.detail.as_ref().filter(|_| shown_keys(a, !menu.disabled && a.enabled).is_none())
        {
            if !detail.prefix.is_empty() {
                pref_w = pref_w.max(f32::from(style::text_width(detail.prefix.clone(), style::SMALL_SIZE, font.clone())).ceil());
            }
            if let Some((st, tone)) = &detail.status {
                let st_font = if matches!(tone, DetailTone::Warning | DetailTone::Error) { style::ui_font(FontWeight::BOLD) } else { font.clone() };
                stat_w = stat_w.max(f32::from(style::text_width(st.clone(), style::SMALL_SIZE, st_font)).ceil());
            }
        }
    }
    (pref_w, stat_w)
}

/// Anchor the final digit of a count before snapping the rest of the
/// number. Half a pixel of clearance keeps rounding the preceding digits
/// from pushing the number past the right edge.
fn count_position(g: &mut Painter, right: Pixels, text: &SharedString, font: &olo_interface::Font) -> Option<(Pixels, f32)> {
    if !text.ends_with(|c: char| c.is_ascii_digit()) || !text.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '\u{a0}' | '\u{202f}')) {
        return None;
    }
    let run = olo_interface::TextRun { len: text.len(), font: font.clone(), color: Hsla::default(), background_color: None, underline: None, strikethrough: None, size: None };
    let line = g.text_system().shape_line(text.clone(), px(style::SMALL_SIZE), &[run], None);
    let before = line.x_for_index(text.len() - 1);
    let scale = g.scale_factor();
    let last = (f32::from(right - (line.width - before)) * scale - 0.5).floor();
    // Spread the fractional advance over the gaps so the final glyph
    // has the same subpixel position as a single digit.
    let snapped = style::snap_coord(g, before);
    let gaps = line.runs.iter().map(|run| run.glyphs.len()).sum::<usize>().saturating_sub(1);
    let spacing = if gaps == 0 { 0. } else { f32::from(snapped - before) / gaps as f32 };
    Some((px(last / scale) - snapped, spacing))
}

/// A popup's rows as they stand on the device's pixels, `scale` of them
/// to a point: every item the same whole number of pixels tall, every
/// separator too, and the pad over the first item, each row from where
/// the one before it ended. (Laid out in points, a separator was 12.5
/// pixels at 1.25× and came out 12 or 13 by where it fell, so a menu's
/// separators stood unlike one another and a pixel nearer one row than
/// the next: "At 1.25x, 1.5x, and 1.75x, the separators within the same
/// menu visibly differ from one another", Gemini 4 Neon's look at Rex's
/// menus, 2026-11-28.) At 1×, 1.5× and 2× it is the points as they are.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pitch {
    scale: f32,
    /// Device pixels: the pad over the first item, an item, a separator.
    pad: f32,
    item: f32,
    separator: f32,
}

impl Pitch {
    fn at(scale: f32) -> Pitch {
        let s = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        Pitch { scale: s, pad: (POPUP_PAD * s).round(), item: (ITEM_HEIGHT * s).round(), separator: (SEPARATOR_HEIGHT * s).round() }
    }

    /// How tall `item` is, in device pixels.
    fn pixels(&self, item: &MenuItem) -> f32 {
        if matches!(item, MenuItem::Separator) { self.separator } else { self.item }
    }

    /// How tall `item` is, in points.
    fn height(&self, item: &MenuItem) -> f32 {
        self.pixels(item) / self.scale
    }

    /// How many device pixels whole rows fill, starting at either end.
    fn whole_rows<'a>(&self, rows: impl Iterator<Item = &'a MenuItem>, budget: f32) -> f32 {
        let mut used = 0.0;
        for row in rows {
            let next = used + self.pixels(row);
            if next > budget {
                break;
            }
            used = next;
        }
        used
    }

    /// An item's height in points (the scroll arrows count by them).
    fn item_points(&self) -> f32 {
        self.item / self.scale
    }

    /// The pad over the first item, in points.
    fn pad_points(&self) -> f32 {
        self.pad / self.scale
    }

    /// Where item `i` of `menu` begins below its first, in device pixels.
    fn offset_pixels(&self, menu: &Menu, i: usize) -> f32 {
        menu.items.iter().take(i).enumerate().map(|(i, item)| self.pixels(item) * menu.lines_at(i).len().max(1) as f32).sum()
    }

    /// The same in points.
    fn offset(&self, menu: &Menu, i: usize) -> f32 {
        self.offset_pixels(menu, i) / self.scale
    }

    /// A popup's height for `content` points of rows: whole points (a
    /// popup's size is), with at least the pad over and under them.
    fn popup_height(&self, content: f32) -> f32 {
        (2.0 * self.pad_points() + content - 1e-3).ceil()
    }
}

fn arrow_column(menu: &Menu) -> f32 {
    if menu.items.iter().any(|i| matches!(i, MenuItem::Submenu(m) if m.detail.is_some() || m.opener.as_ref().is_some_and(|o| o.keys.is_some()))) { olo_kit_base::metrics::SPACING } else { 0.0 }
}

/// An item's keys as its row shows them: none while it is dimmed with a
/// detail, which says why in their place (keys do nothing then).
fn shown_keys(a: &Action, enabled: bool) -> Option<&SharedString> {
    a.keys.as_ref().filter(|_| enabled || a.detail.is_none())
}

/// A submenu's keys as its row shows them, by the same rule: its opener's, unless every
/// item in it is dimmed and its row says why.
fn shown_opener_keys(m: &Menu, parent_enabled: bool) -> Option<&SharedString> {
    m.opener.as_ref().and_then(|o| o.keys.as_ref()).filter(|_| (parent_enabled && m.any_enabled()) || m.detail.is_none())
}

/// A popup's size for `menu`, at `scale` (its window's: [`Pitch`]).
#[cfg(test)]
fn popup_size(menu: &Menu, scale: f32, least: f32) -> (f32, f32) {
    popup_size_hung(menu, scale, least, false)
}

/// How much less than [`ITEM_RIGHT`] a menu hung from a control may keep
/// at its right, to end where the control ends.
const SNUG: f32 = 8.0;

/// [`popup_size`]; `snug`, hung from a control (`least` its width): within
/// [`SNUG`] of it, as wide as it, its right margin the less, so the two
/// right edges meet. (New ▾'s menu stood 4 points past New ▾, near enough
/// to read as a slip: Opus's and Neon's looks, 2026-11-29.)
fn popup_size_hung(menu: &Menu, scale: f32, least: f32, snug: bool) -> (f32, f32) {
    let pitch = Pitch::at(scale);
    let (mut label_w, mut key_w) = (0.0f32, 0.0f32);
    // (The widest label with nothing to its right: see below.)
    let mut alone_w = 0.0f32;
    let mut has_detail = false;
    let mut has_keys = false;
    let font = style::ui_font(FontWeight::NORMAL);
    for item in &menu.items {
        match item {
            MenuItem::Action(a) if menu.note_lines.is_some() && a.informational && !a.heading => continue,
            MenuItem::Action(a) => {
                let indent = a.tree.as_ref().map_or(0.0, TreeBranch::indent);
                let mark = a.window_emoji.as_ref().map_or(0.0, |emoji| crate::window_emoji::advance(emoji, scale));
                let w = indent + mark + f32::from(style::text_width(a.label.clone(), style::PLAIN_SIZE, font.clone()));
                if let Some(keys) = shown_keys(a, !menu.disabled && a.enabled) {
                    has_keys = true;
                    key_w = key_w.max(style::key_combo_column_width(keys));
                    label_w = label_w.max(w);
                } else if a.detail.is_some() {
                    has_detail = true;
                    label_w = label_w.max(w);
                } else {
                    alone_w = alone_w.max(w);
                }
            }
            MenuItem::Submenu(m) => {
                label_w = label_w.max(f32::from(style::text_width(m.title.clone(), style::PLAIN_SIZE, font.clone())));
                has_keys = true;
                // (Its keys, or where it has none its detail, as its row draws one or the other.)
                key_w = key_w.max(match shown_opener_keys(m, !menu.disabled) {
                    Some(keys) => style::key_combo_column_width(keys),
                    None => m.detail.as_ref().map_or(10.0, |detail| f32::from(style::text_width(detail.clone(), style::SMALL_SIZE, font.clone())).ceil().max(10.0)),
                });
            }
            MenuItem::Separator => {}
        }
    }
    let (pref_w, stat_w) = if has_detail { detail_columns(menu) } else { (0.0, 0.0) };
    let detail_total = pref_w + if pref_w > 0.0 && stat_w > 0.0 { DETAIL_COL_GAP } else { 0.0 } + stat_w;
    let labels = labels_width(label_w, alone_w, has_keys.then_some(key_w + arrow_column(menu)), detail_total);
    // On the two-point grid: whole device pixels at 1×, 1.5× and 2×.
    let natural = columns(menu).1 + labels + ITEM_RIGHT;
    let inner = if snug && natural > least && natural - least <= SNUG { least } else { natural.max(least) };
    let w = (inner / 2.0).ceil() * 2.0;
    (w + 2.0 * POPUP_BORDER, pitch.popup_height(pitch.offset(menu, menu.items.len())))
}

/// The room a popup's labels and what stands right of them take:
/// `beside`, the widest label with keys or a detail to its right;
/// `alone`, the widest with neither; `keys`, the keys' column where any
/// item has keys; `detail`, the detail columns' width (none: 0).
///
/// A label with nothing to its right keeps no room for the detail
/// columns: it runs under them, so a long command at a menu's foot
/// ("Stop 2 Subagents and 1 Command…") doesn't push every row's details
/// a hand's width from their names. Among keys every label keeps clear
/// of their column, as menus do.
fn labels_width(beside: f32, alone: f32, keys: Option<f32>, detail: f32) -> f32 {
    match keys {
        Some(key_w) => beside.max(alone) + SHORTCUT_GAP + key_w.max(detail),
        None if detail > 0.0 => (beside + DETAIL_LABEL_GAP + detail).max(alone),
        None => beside.max(alone),
    }
}

/// Opens `menu` over the window, its top left at `corner` of `anchor`
/// (in the window's content). `on_choose` gets the command chosen, in
/// the window.
pub fn popup(cx: &mut WindowCx, menu: Menu, anchor: Bounds<Pixels>, corner: Corner, on_choose: impl Fn(&str, &mut WindowCx) + 'static) -> Option<LocalWindow<MenuPopup>> {
    open_first(cx, menu, Place { anchor, corner, least: hung_from(anchor), ..Place::default() }, Rc::new(on_choose), None)
}

/// What a menu's lit row becomes as the pointer moves over `row` (None:
/// over none of its rows, in its padding), `selectable` whether that row
/// can be chosen: that row; none over one that can't be (dimmed, a note,
/// a separator), as BeOS's menus and a Mac's have it; as it was off the
/// rows. (Kept lit over a dimmed row, Return chose the row the pointer
/// had left: the Round 2 pictures, 2026-11-29.)
fn lit_after(selected: Option<usize>, row: Option<usize>, selectable: bool) -> Option<usize> {
    match row {
        Some(i) => selectable.then_some(i),
        None => selected,
    }
}

/// How narrow a menu hung from `anchor` may be: from a control narrower
/// than a menu (a menu button), as wide as the control (a button's least
/// width at least) or what it says, whichever is wider, not
/// [`MIN_WIDTH`] (New ▾'s Folder and Text File were 122 points for 45 of
/// words, 42 wider than the button: Opus's look, 2026-11-28); from a wider
/// one, or a point (a context menu), as menus are.
fn hung_from(anchor: Bounds<Pixels>) -> Option<f32> {
    // (A point, a pointer's place, is no control.)
    (anchor.size.width > px(1.0)).then(|| f32::from(anchor.size.width).clamp(olo_kit_base::metrics::BUTTON_MIN_WIDTH, MIN_WIDTH + 2.0 * POPUP_BORDER) - 2.0 * POPUP_BORDER)
}

/// [`popup`], and `on_close` once it has gone, chosen from or not (after
/// `on_choose`): what opened it shows it open until then (Deskbar's
/// rows).
pub fn popup_then(
    cx: &mut WindowCx,
    menu: Menu,
    anchor: Bounds<Pixels>,
    corner: Corner,
    on_choose: impl Fn(&str, &mut WindowCx) + 'static,
    on_close: impl Fn(&mut WindowCx) + 'static,
) -> Option<LocalWindow<MenuPopup>> {
    open_first(cx, menu, Place { anchor, corner, least: hung_from(anchor), ..Place::default() }, Rc::new(on_choose), Some(Rc::new(on_close)))
}

/// Opens `menu` over `field` (in the window's content) with item
/// `current` lying over it, chosen, as a menu field's on BeOS, and at
/// least as wide as the field.
pub fn popup_over(cx: &mut WindowCx, menu: Menu, field: Bounds<Pixels>, current: usize, on_choose: impl Fn(&str, &mut WindowCx) + 'static) -> Option<LocalWindow<MenuPopup>> {
    // (The chosen item's words on the field's: its label stands
    // `LABEL_LIFT` over its row's middle, the field's on its own.)
    let pitch = Pitch::at(olo_interface::scale_factor());
    let center = pitch.pad_points() + pitch.offset(&menu, current) + pitch.item_points() / 2.0 - LABEL_LIFT;
    let dy = center - f32::from(field.size.height) / 2.0;
    // The field and the item each snap their own baseline to a device pixel.
    let caps = style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0;
    let baseline = |y: f32| ((y + caps) * pitch.scale).round();
    let top = baseline(f32::from(field.center().y)) - baseline(center);
    // (Its words over the field's: the chosen item's on the field's own,
    // as far left as its check column, and as much wider, so the field is
    // still covered to its right end. At the field's left edge, the words
    // stood a check mark's width right of the field's: both looks at Rex's
    // Agent sessions row.)
    let dx = (POPUP_BORDER + columns(&menu).1 - olo_kit_base::metrics::TEXT_INSET).max(0.0).round();
    // Wayland takes the whole part of the anchor. Keep the field as
    // the anchor for clicks and put the menu on the nearest point.
    let field_x = f32::from(field.left());
    let left = field_x.round() - dx;
    let right = f32::from(field.right());
    let mut min_width = (right - left).round();
    // The compositor rounds the position and the buffer width to
    // device pixels separately. Cover the field through its last pixel.
    if (left * pitch.scale).round() + (min_width * pitch.scale).round() < (right * pitch.scale).round() {
        min_width += 1.0;
    }
    let place = Place { anchor: field, corner: Corner::TopLeft, offset: point(px(left - field_x.trunc()), px(-dy.round())), min_width, least: None, selected: Some((current, top)), lit: None };
    open_first(cx, menu, place, Rc::new(on_choose), None)
}

/// Opens `menu` under `field` (in the window's content), at least as
/// wide as it, with the item whose command is `lit` lit as it opens: a
/// menu field's that opens below ([`MenuField::opens_below`], and a
/// field of several's). With `kept`, an item that [`Menu::stays`] leaves
/// it open, and `kept` gets its command and the menu as it shows, to
/// change; every other item goes to `on_choose` and closes it.
///
/// [`MenuField::opens_below`]: crate::widgets::MenuField::opens_below
pub(crate) fn popup_hung(
    cx: &mut WindowCx,
    menu: Menu,
    field: Bounds<Pixels>,
    lit: Option<&str>,
    kept: Option<OnKept>,
    on_choose: impl Fn(&str, &mut WindowCx) + 'static,
) -> Option<LocalWindow<MenuPopup>> {
    // (As it's shown, so the lit item's place is its place there.)
    let menu = menu.tidied();
    let lit = lit.filter(|_| !menu.disabled).and_then(|command| menu.items.iter().position(|item| matches!(item, MenuItem::Action(a) if a.enabled && a.command == command)));
    let place = Place { anchor: field, corner: Corner::BottomLeft, min_width: f32::from(field.size.width).round(), least: hung_from(field), lit, ..Place::default() };
    let handle = open_first(cx, menu, place, Rc::new(on_choose), None)?;
    if let Some(kept) = kept {
        handle.update(cx, |popup, _| popup.kept = Some(kept));
    }
    Some(handle)
}

/// The menu open over a window (not its menu bar's, which keeps its
/// own), from where, and the one a press in the window just put away;
/// a button that opens a menu just clicked ([`menu_button_clicked`]),
/// and those held down while the menus they opened are open.
#[derive(Default)]
struct Popped {
    menu: Option<(LocalWindow<MenuPopup>, Bounds<Pixels>)>,
    closed: Option<Bounds<Pixels>>,
    clicked: Option<MenuButton>,
    held: Vec<(WindowId, Rc<Cell<bool>>, NodeRef)>,
}

/// A button that opens a menu, just clicked: where it is, what says
/// it's held down (its drawing reads it), its element, and when.
struct MenuButton {
    bounds: Bounds<Pixels>,
    held: Rc<Cell<bool>>,
    node: NodeRef,
    at: Instant,
}

/// How long after a menu button's click the menu it opens may come
/// (an app may open it from a message of its own, a moment later).
const MENU_BUTTON_WAIT: Duration = Duration::from_secs(2);

/// A button that opens a menu (`Button::menu`) was clicked, in the
/// handler of its click, before its own: the menu that opens next over
/// the window from a place within it holds it down while it's open
/// (`held` set, its element drawn again, and again as it goes), as
/// BeOS's menu fields and a Mac's pop-up buttons stay pressed (Opus's
/// look at Passwords' SSH key editor, 2026-11-24: "New should also look
/// pressed (sunken bevel) while its menu is open").
pub(crate) fn menu_button_clicked(cx: &mut WindowCx, held: Rc<Cell<bool>>) {
    let Some(node) = cx.listener_node() else { return };
    let bounds = cx.listener_bounds();
    cx.window_state::<Popped>().clicked = Some(MenuButton { bounds, held, node, at: Instant::now() });
}

/// The menu `menu` opened from `anchor`: a menu button clicked just
/// before, within which it opens, is held down while it's open.
fn hold_menu_button(cx: &mut WindowCx, menu: WindowId, anchor: Bounds<Pixels>) {
    let popped = cx.window_state::<Popped>();
    let Some(button) = popped.clicked.take() else { return };
    if button.at.elapsed() > MENU_BUTTON_WAIT || !button.bounds.contains(&anchor.origin) {
        return;
    }
    button.held.set(true);
    popped.held.push((menu, button.held, button.node));
    cx.repaint_node(button.node);
}

/// The menu `menu` has gone: what it held down is let go.
fn let_go_menu_buttons(cx: &mut WindowCx, menu: Option<WindowId>) {
    let popped = cx.window_state::<Popped>();
    let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut popped.held).into_iter().partition(|(w, ..)| Some(*w) == menu);
    popped.held = kept;
    for (_, held, node) in gone {
        held.set(false);
        cx.repaint_node(node);
    }
}

/// A press in the window (its frame sees every one): a menu open over it
/// goes, as a press outside a menu puts it away (the compositor hands an
/// app's own window the presses outside its menu); and that press
/// doesn't open it again, on what opened it.
pub(crate) fn press_in(at: Point<Pixels>, cx: &mut WindowCx) {
    let popped = cx.window_state::<Popped>();
    let taken = popped.menu.take();
    popped.closed = taken.as_ref().map(|(_, anchor)| *anchor);
    if let Some((menu, _)) = taken {
        menu.update(cx, |m, cx| m.close(cx));
    }
    // The menu bar's menu too: a press anywhere in the window puts it
    // away, its own title's included (which then leaves it away), but
    // for the first press on the title of one that slid open.
    let bar = cx.window_state::<Bar>();
    bar.closed = None;
    let open = match bar.open {
        Some((i, _, title)) if !bar.pressed && title.contains(&at) => {
            bar.pressed = true;
            let _ = i;
            None
        }
        Some((i, ..)) => {
            bar.closed = Some(i);
            bar.open.take()
        }
        None => None,
    };
    if let Some((_, menu, _)) = open {
        bar.shared.open.set(None);
        menu.update(cx, |m, cx| m.close(cx));
        repaint_bar(cx);
    }
}

/// Opens a first menu over the window (see [`Popped`]).
fn open_first(cx: &mut WindowCx, menu: Menu, place: Place, on_choose: OnChoose, on_close: Option<OnClose>) -> Option<LocalWindow<MenuPopup>> {
    let popped = cx.window_state::<Popped>();
    // The press that put it away, on what opened it: away it stays.
    if popped.closed.take() == Some(place.anchor) {
        popped.clicked = None;
        if let Some(f) = on_close {
            f(cx);
        }
        return None;
    }
    if let Some((old, _)) = popped.menu.take() {
        old.update(cx, |m, cx| m.close(cx));
    }
    let anchor = place.anchor;
    let origin = cx.window_id();
    // Gone (chosen from, put away, a click elsewhere): no menu open over
    // the window, unless another has opened since.
    let mine: Rc<Cell<Option<WindowId>>> = Rc::default();
    let closing = mine.clone();
    let gone: OnClose = Rc::new(move |cx: &mut WindowCx| {
        let popped = cx.window_state::<Popped>();
        if popped.menu.as_ref().is_some_and(|(m, _)| Some(m.id()) == closing.get()) {
            popped.menu = None;
        }
        let_go_menu_buttons(cx, closing.get());
        if let Some(f) = &on_close {
            f(cx);
        }
    });
    let handle = open(cx, menu, place, on_choose, Parent::Standalone, origin, Some(gone))?;
    mine.set(Some(handle.id()));
    cx.window_state::<Popped>().menu = Some((handle, anchor));
    hold_menu_button(cx, handle.id(), anchor);
    Some(handle)
}

/// Where a popup opens and how it starts.
#[derive(Clone, Copy)]
struct Place {
    anchor: Bounds<Pixels>,
    corner: Corner,
    offset: Point<Pixels>,
    min_width: f32,
    /// How narrow it may be ([`MIN_WIDTH`] where None).
    least: Option<f32>,
    /// The item over its field and the menu top that aligns their
    /// baselines, in device pixels relative to the parent.
    selected: Option<(usize, f32)>,
    /// The item lit as it opens, in a menu hung from what it opened
    /// from ([`popup_hung`]).
    lit: Option<usize>,
}

impl Default for Place {
    fn default() -> Place {
        Place { anchor: Bounds::default(), corner: Corner::TopLeft, offset: Point::default(), min_width: 0.0, least: None, selected: None, lit: None }
    }
}

/// A context menu at `position` (the pointer, in the window's content).
pub fn context_menu(cx: &mut WindowCx, menu: Menu, position: Point<Pixels>, on_choose: impl Fn(&str, &mut WindowCx) + 'static) -> Option<LocalWindow<MenuPopup>> {
    open_first(cx, menu, context_place(position), Rc::new(on_choose), None)
}

/// Where a context menu opens: at the pointer's point, as wide as menus
/// are at least ([`MIN_WIDTH`]), whichever way it's opened. (Through
/// `popup`, its point was taken for a narrow control's width, and the
/// same menu was 42 points narrower than `context_menu_then`'s: Astra's
/// review, 2026-11-29.)
fn context_place(position: Point<Pixels>) -> Place {
    Place { anchor: Bounds { origin: position, size: size(px(1.0), px(1.0)) }, corner: Corner::TopLeft, ..Place::default() }
}

/// [`context_menu`], and `on_close` once it has gone, chosen from or not
/// (after `on_choose`): for a menu that is all its window is for (a
/// window's menu over a clear layer).
pub fn context_menu_then(
    cx: &mut WindowCx,
    menu: Menu,
    position: Point<Pixels>,
    on_choose: impl Fn(&str, &mut WindowCx) + 'static,
    on_close: impl Fn(&mut WindowCx) + 'static,
) -> Option<LocalWindow<MenuPopup>> {
    open_first(cx, menu, context_place(position), Rc::new(on_choose), Some(Rc::new(on_close)))
}

/// The menu open over the window `cx` is now (a menu button's, a
/// context menu, a pop-up field's), as it was given; None while none
/// is (the menu bar's are its own). What a person sees over the window,
/// for a test of a control that opens one to read.
pub fn shown(cx: &mut WindowCx) -> Option<Menu> {
    let handle = cx.window_state::<Popped>().menu.as_ref().map(|(handle, _)| *handle)?;
    handle.update(cx, |popup, _| popup.menu.clone())
}

/// Chooses `command` in the menu open over the window `cx` is, as a
/// click on its row does: the window is handed the command, and every
/// menu closes. False where none is open, or it has no such item that
/// can be chosen now.
pub fn choose_shown(cx: &mut WindowCx, command: &str) -> bool {
    let Some(handle) = cx.window_state::<Popped>().menu.as_ref().map(|(handle, _)| *handle) else { return false };
    let dispatch = |popup: &MenuPopup, needs_kept: bool| {
        popup.menu.items.iter().enumerate().find_map(|(i, item)| match item {
            MenuItem::Action(a) if a.command == command && (!needs_kept || a.stays) && popup.selectable(i) => Some(a.popup_command().clone()),
            _ => None,
        })
    };
    // (One that stays, in a menu that stays open for it: handed over with
    // the menu, which stays. `MenuPopup::take`.)
    let stays = handle.update(cx, |popup, _| {
        let kept = popup.kept.clone()?;
        let dispatch = dispatch(popup, true)?;
        Some((kept, popup.menu.clone(), dispatch))
    });
    if let Some(Some((kept, mut menu, dispatch))) = stays {
        kept(&dispatch, &mut menu, cx);
        handle.update(cx, |popup, cx| {
            popup.keep(menu, cx);
            cx.invalidate();
        });
        return true;
    }
    let chosen = handle.update(cx, |popup, _| dispatch(popup, false).map(|command| (popup.on_choose.clone(), command)));
    let Some(Some((on_choose, dispatch))) = chosen else { return false };
    // (Handed here, in the window it opened over: `MenuPopup::take` reaches this window
    // from the menu's own, which it can't from inside it.)
    on_choose(&dispatch, cx);
    handle.update(cx, |popup, cx| popup.close_all(cx));
    true
}

/// Puts away every menu open over `cx`'s window, as Escape puts one
/// away, and chooses nothing: its menu bar's menu with the submenus open
/// from it, and a menu button's, a context menu or a pop-up field's. A
/// menu open over another window stays. A window calls it when it comes
/// to show something else than its open menus speak of. Agent Armada
/// calls it when another project comes into the window: until then,
/// Project's commands chosen after the change acted on the new project.
pub fn put_away(cx: &mut WindowCx) {
    if cx.window_state::<Bar>().open.is_some() {
        close_bar_menu(cx);
    }
    if let Some((popup, _)) = cx.window_state::<Popped>().menu.take() {
        popup.update(cx, |m, cx| m.close(cx));
    }
}

/// The menus open over `cx`'s window, as they were given: the one
/// opened first (its menu bar's, a menu button's, a context menu, a
/// pop-up field's), then each submenu open from it in turn. Empty while
/// none is. What a person sees over the window, for a test of what opens
/// and puts away its menus.
pub fn open_menus(cx: &mut WindowCx) -> Vec<Menu> {
    let bar = cx.window_state::<Bar>().open.map(|(_, popup, _)| popup);
    let popped = cx.window_state::<Popped>().menu.as_ref().map(|(popup, _)| *popup);
    let mut open = Vec::new();
    for first in [bar, popped].into_iter().flatten() {
        let mut next = Some(first);
        while let Some(popup) = next.filter(|p| p.is_open(cx)) {
            let Some((menu, sub)) = popup.update(cx, |m, _| (m.menu.clone(), m.sub.map(|(_, child)| child))) else { break };
            open.push(menu);
            next = sub;
        }
    }
    open
}

enum Parent {
    Standalone,
    Bar,
    Menu { popup: LocalWindow<MenuPopup>, bar_root: Option<WindowId> },
}

/// Opens a menu over `cx`. Commands go to the original window even
/// when the menu hangs from another menu.
fn open(cx: &mut WindowCx, menu: Menu, place: Place, on_choose: OnChoose, parent: Parent, origin: WindowId, on_close: Option<OnClose>) -> Option<LocalWindow<MenuPopup>> {
    // A shortcut opens the menu without moving the pointer off its tip.
    crate::tip::cancel(cx);
    // (A menu field's items stay as counted: one of them lies over it.)
    let mut menu = if place.selected.is_none() { menu.tidied() } else { menu };
    if place.selected.is_some() {
        menu.note_lines = None;
    }
    // (On the pixels of the window it opens over, as it will be.)
    let scale = olo_interface::scale_factor();
    let pitch = Pitch::at(scale);
    let (w, mut full_h) = popup_size_hung(&menu, scale, place.least.unwrap_or(MIN_WIDTH), place.least.is_some());
    let w = w.max(place.min_width);
    if menu.note_lines.is_some() {
        menu.fit_notes(w);
        full_h = pitch.popup_height(pitch.offset(&menu, menu.items.len()));
    }
    let Place { anchor, corner, mut offset, selected, lit, .. } = place;
    // Taller than the display: as tall as it allows, its items scrolled
    // (the one chosen in view: a pop-up field's over the field still).
    let room = crate::app::display_height(cx) - 2.0 * SCREEN_MARGIN;
    let (pad, item) = (pitch.pad_points(), pitch.item_points());
    let h = if full_h <= room {
        full_h
    } else {
        // Budget for one arrow. ScrollEnds accounts for separators within that height.
        let n = ((room - 2.0 * pad - ARROW_HEIGHT) / item).floor().max(4.0);
        (2.0 * pad + ARROW_HEIGHT + n * item).ceil()
    };
    let content = pitch.offset(&menu, menu.items.len());
    let mut scroll = 0.0;
    let (selected, field_top) = selected.unzip();
    let mut field_lift = None;
    if h < full_h
        && let Some(i) = selected
    {
        let view = h - 2.0 * pad - 2.0 * ARROW_HEIGHT;
        scroll = (pitch.offset(&menu, i) - (view - item) / 2.0).clamp(0.0, (content - (h - 2.0 * pad)).max(0.0));
        offset.y += px(scroll);
    } else if let Some(top) = field_top {
        // Wayland places the popup in whole points. At 1.5× a baseline
        // can fall between two such positions. Move the captions and
        // their marks together by the remaining pixel, leaving hits alone.
        let y = (top / scale).round();
        offset.y = px(y - f32::from(anchor.top()).trunc());
        let missed = (y * scale).round() - top;
        if missed != 0.0 {
            field_lift = Some((scale, LABEL_LIFT + missed / scale));
        }
    }
    // (A hung menu stays where it hangs: its lit item is scrolled into
    // view once it knows its height, `reveal`.)
    let selected = selected.or(lit);
    let owner = cx.window_id();
    let spec = WindowSpec { kind: WindowKind::Popup { parent: owner, anchor, corner, offset }, ..WindowSpec::new(menu.title.clone(), w, h) };
    let privacy = crate::agent::popup_privacy(cx);
    cx.open_window_here(spec, move |cx| {
        *cx.window_state::<crate::agent::Privacy>() = privacy;
        // (A menu isn't a window's layout: the review leaves it out.)
        cx.window_state::<crate::review::NotReviewed>().0 = true;
        let counts = counts(&menu);
        let (parent_menu, bar_root) = match parent {
            Parent::Bar => (None, Some(cx.window_id())),
            Parent::Menu { popup, bar_root } => (Some(popup), bar_root),
            Parent::Standalone => (None, None),
        };
        let ends = ScrollEnds::new(&menu, pitch, h, counts, field_lift);
        let mut popup = MenuPopup {
            menu,
            selected,
            field_lift,
            on_choose,
            kept: None,
            typing: TypeSelect::default(),
            #[cfg(test)]
            put: (anchor, corner, offset),
            origin,
            parent_menu,
            bar_root,
            sub: None,
            pending_release: None,
            scroll: Cell::new(scroll),
            height: h,
            scrolling: None,
            pointer: None,
            on_close,
            ends: Cell::new(ends),
            counts,
        };
        if lit.is_some() {
            popup.reveal();
        }
        popup
    })
}

/// A menu showing.
pub struct MenuPopup {
    menu: Menu,
    selected: Option<usize>,
    /// A field's adjusted label lift applies only at its opening scale.
    field_lift: Option<(f32, f32)>,
    on_choose: OnChoose,
    /// What gets an item that stays, where this menu stays open for it
    /// ([`popup_hung`]).
    kept: Option<OnKept>,
    /// What's being typed to go to an item ([`Self::type_to`]).
    typing: TypeSelect,
    /// Where the display was asked to put it, for a test of what opens
    /// one: its top left at this corner of what it opened from, moved by
    /// this much.
    #[cfg(test)]
    put: (Bounds<Pixels>, Corner, Point<Pixels>),
    /// The window the first menu opened over, where commands go.
    origin: WindowId,
    /// The menu this one is a submenu of.
    parent_menu: Option<LocalWindow<MenuPopup>>,
    /// The top popup identifies this chain even if the bar has since
    /// opened a different menu at the same title.
    bar_root: Option<WindowId>,
    /// The submenu open from an item.
    sub: Option<(usize, LocalWindow<MenuPopup>)>,
    /// A command that became available under the pointer needs a new
    /// press. Releasing the button that opened the menu mustn't run it.
    pending_release: Option<usize>,
    /// The window keeps its opening height. Moving to a different
    /// scale can change how far the rows scroll within it.
    scroll: Cell<f32>,
    height: f32,
    /// Scrolling while the pointer rests on an arrow: which way, the
    /// ticks doing it and when the last was; and where the pointer last
    /// was (the item under it is the one lit as the items scroll by).
    scrolling: Option<(f32, TimerId, Instant)>,
    pointer: Option<Point<Pixels>>,
    /// Told, in the window it opened over, once it has gone.
    on_close: Option<OnClose>,
    /// The edges at the scale we last drew, also used for pointer events.
    ends: Cell<ScrollEnds>,
    /// Counts of items and separators for a change of scale.
    counts: (usize, usize),
}

/// The row of `rows` under `p`: each from its top and left to (not
/// including) its bottom and right, so a point on the line between two
/// rows is the lower's. One test for a click and for the wheel's lit row:
/// a click took the upper (both edges in) where the wheel lit the lower,
/// and Return and a click at one still pointer ran two commands, or none
/// where the upper was dimmed (Astra's review, 2026-11-29).
fn row_hit(mut rows: impl Iterator<Item = (usize, Bounds<Pixels>)>, p: Point<Pixels>) -> Option<usize> {
    rows.find(|(_, r)| p.x >= r.left() && p.x < r.right() && p.y >= r.top() && p.y < r.bottom()).map(|(i, _)| i)
}

/// How tall a menu of `counts` items and separators is at `pitch`, in
/// points: its rows' device pixels, summed as they're laid.
fn content_of(counts: (usize, usize), pitch: &Pitch) -> f32 {
    (counts.0 as f32 * pitch.item + counts.1 as f32 * pitch.separator) / pitch.scale
}

/// How many items (submenus too) and separators `menu` has.
fn counts(menu: &Menu) -> (usize, usize) {
    menu.rows().fold((0, 0), |(items, separators), row| match row {
        MenuItem::Separator => (items, separators + 1),
        _ => (items + 1, separators),
    })
}

/// A separator takes about half a row. Count whole rows from each end
/// independently, since the first and last pages can have different
/// separators. The arrow on each page gets the pixels left over.
#[derive(Clone, Copy)]
struct ScrollEnds {
    pitch: Pitch,
    lift: f32,
    max_scroll: f32,
    bottom: f32,
    first_bottom: f32,
    last_top: f32,
}

impl ScrollEnds {
    fn new(menu: &Menu, mut pitch: Pitch, height: f32, counts: (usize, usize), field_lift: Option<(f32, f32)>) -> Self {
        let scale = pitch.scale;
        let lift = field_lift.filter(|(s, _)| *s == scale).map_or(LABEL_LIFT, |(_, lift)| lift);
        let pixels = (height * scale).round();
        let content = (content_of(counts, &pitch) * scale).round();
        // A popup keeps its height across a scale change. If rounding
        // the two pads down keeps the last row visible, use those pixels
        // before replacing a whole row with a scroll arrow.
        let pad = ((pixels - content) / 2.).floor();
        if pad >= (POPUP_PAD * scale).floor() {
            pitch.pad = pitch.pad.min(pad);
        }
        let bottom = pixels - pitch.pad;
        let room = bottom - pitch.pad;
        let max_scroll = (content - room).max(0.0) / scale;
        let mut ends = Self { pitch, lift, max_scroll, bottom: bottom / scale, first_bottom: bottom / scale, last_top: pitch.pad_points() };
        if max_scroll > 0.0 {
            let budget = room - (ARROW_HEIGHT * scale).round();
            ends.first_bottom = (pitch.pad + pitch.whole_rows(menu.rows(), budget)) / scale;
            ends.last_top = (bottom - pitch.whole_rows(menu.rows().rev(), budget)) / scale;
        }
        ends
    }
}

/// What a menu is told: a moment has passed with the pointer resting on
/// a scroll arrow.
#[derive(Clone)]
pub enum PopupMessage {
    Tick,
}

impl MenuPopup {
    fn selectable(&self, i: usize) -> bool {
        !self.menu.disabled
            && match &self.menu.items[i] {
                MenuItem::Action(a) => a.enabled,
                MenuItem::Submenu(m) => m.any_enabled(),
                MenuItem::Separator => false,
            }
    }

    fn step(&self, dir: isize) -> Option<usize> {
        let n = self.menu.items.len() as isize;
        let mut i = self.selected.map(|i| i as isize).unwrap_or(if dir > 0 { -1 } else { n });
        for _ in 0..n {
            i = (i + dir).rem_euclid(n);
            if self.selectable(i as usize) {
                return Some(i as usize);
            }
        }
        None
    }

    /// How its rows stand on the pixels it was last drawn on.
    fn pitch(&self) -> Pitch {
        self.ends.get().pitch
    }

    /// Each item's index and where it is in a menu `width` wide (as
    /// scrolled now), on device pixels.
    fn rows(&self, width: Pixels) -> impl Iterator<Item = (usize, Bounds<Pixels>)> + '_ {
        let pitch = self.pitch();
        let s = pitch.scale;
        let mut top = pitch.pad - (self.scrolled() * s).round();
        self.menu.items.iter().enumerate().map(move |(i, item)| {
            let h = pitch.pixels(item) * self.menu.lines_at(i).len().max(1) as f32;
            let row = Bounds::from_corners(point(px(POPUP_BORDER), px(top / s)), point(width - px(POPUP_BORDER), px((top + h) / s)));
            top += h;
            (i, row)
        })
    }

    /// Where item `i` is in a menu `width` wide (as scrolled now).
    fn row(&self, i: usize, width: Pixels) -> Bounds<Pixels> {
        self.rows(width).nth(i).map_or_else(Bounds::default, |(_, r)| r)
    }

    /// The row under `p` in a menu `width` wide, as a click and the wheel
    /// both find it (`row_hit`; not under a scroll arrow).
    fn row_at(&self, p: Point<Pixels>, width: Pixels) -> Option<usize> {
        // (Not under a scroll arrow.)
        if self.arrow_at(p).is_some() {
            return None;
        }
        row_hit(self.rows(width), p)
    }

    /// How far it can scroll.
    fn max_scroll(&self) -> f32 {
        self.ends.get().max_scroll
    }

    /// How much of them shows: its height less its pads, at its pitch now.
    fn view_h(&self) -> f32 {
        self.ends.get().bottom - self.pitch().pad_points()
    }

    /// How far down it's scrolled, kept within what it can scroll at its
    /// pitch now.
    fn scrolled(&self) -> f32 {
        self.scroll.get().clamp(0.0, self.max_scroll())
    }

    /// The exposed rows run from the bottom of Scroll Up to the top
    /// of Scroll Down. Between the ends both arrows have their usual height.
    fn item_edges(&self) -> (f32, f32) {
        let ends = self.ends.get();
        let pad = ends.pitch.pad_points();
        let bottom = ends.bottom;
        let scale = ends.pitch.scale;
        let scroll = (self.scrolled() * scale).round();
        let max = (ends.max_scroll * scale).round();
        if max == 0.0 {
            (pad, bottom)
        } else if scroll == 0.0 {
            (pad, ends.first_bottom)
        } else if scroll == max {
            (ends.last_top, bottom)
        } else {
            (pad + ARROW_HEIGHT, bottom - ARROW_HEIGHT)
        }
    }

    /// The scroll arrow under `p` (window coordinates): -1 up, 1 down.
    fn arrow_at(&self, p: Point<Pixels>) -> Option<f32> {
        let (top, bottom) = self.item_edges();
        let y = f32::from(p.y);
        let pad = self.pitch().pad_points();
        if top > pad && y < top {
            Some(-1.0)
        } else if bottom < self.ends.get().bottom && y >= bottom {
            Some(1.0)
        } else {
            None
        }
    }

    fn scroll_to(&mut self, to: f32) -> bool {
        let to = to.clamp(0.0, self.max_scroll());
        let moved = (to - self.scrolled()).abs() > 0.01;
        self.scroll.set(to);
        moved
    }

    /// The items moved under a still pointer (the wheel, an arrow rested
    /// on): what's under it now lit as the pointer moving there would light
    /// it (`lit_after`: none over a row that can't be chosen, and a
    /// submenu of the row that went by shut). (Only the lit row that could
    /// be was, and Return chose the item that had scrolled away: Astra's
    /// review, 2026-11-29. Not for the keys' own scrolling: the item they
    /// chose stays chosen.)
    fn follow_pointer(&mut self, cx: &mut WindowCx) {
        let Some(p) = self.pointer.filter(|p| self.arrow_at(*p).is_none()) else { return };
        // (The row a click there takes: `row_at`.)
        let under = self.row_at(p, cx.viewport_size().width);
        let now = lit_after(self.selected, under, under.is_some_and(|i| self.selectable(i)));
        if now != self.selected {
            self.selected = now;
            if self.sub.as_ref().is_some_and(|(i, _)| Some(*i) != now) {
                self.close_sub(cx);
            }
        }
    }

    /// The selected item brought into view (between the arrows).
    fn reveal(&mut self) {
        let Some(i) = self.selected else { return };
        if self.max_scroll() <= 0.0 {
            return;
        }
        let pitch = self.pitch();
        let top = pitch.offset(&self.menu, i);
        let h = pitch.height(&self.menu.items[i]);
        let (start, end) = self.item_edges();
        let lo = self.scrolled() + start - pitch.pad_points();
        let hi = self.scrolled() + end - pitch.pad_points();
        if top < lo {
            self.scroll_to(top - ARROW_HEIGHT);
        } else if top + h > hi {
            self.scroll_to(top + h - self.view_h() + ARROW_HEIGHT);
        }
    }

    /// The pointer on an arrow (`dir`), or off them (None): scrolling,
    /// a tick every few milliseconds, while it rests there and there's
    /// more.
    fn rest_on_arrow(&mut self, dir: Option<f32>, cx: &mut Cx<Self>) {
        if dir == self.scrolling.as_ref().map(|(d, ..)| *d) {
            return;
        }
        if let Some((_, timer, _)) = self.scrolling.take() {
            cx.looper().cancel(timer);
        }
        let Some(dir) = dir else { return };
        let timer = cx.every(Duration::from_millis(8), || PopupMessage::Tick);
        self.scrolling = Some((dir, timer, Instant::now()));
    }

    /// Takes the item: a command goes to the window, every menu closes.
    /// One that stays, in a menu that stays open for it, is handed over
    /// with the menu to change, and the menu stays.
    fn take(&mut self, i: usize, cx: &mut Cx<Self>) {
        if !self.selectable(i) {
            return;
        }
        match self.menu.items[i].clone() {
            MenuItem::Action(a) if a.stays && self.kept.is_some() => {
                let Some(kept) = self.kept.clone() else { return };
                let origin = self.origin;
                let mut menu = self.menu.clone();
                olo_interface::with_window_on(cx.looper(), origin, |cx| kept(a.popup_command(), &mut menu, cx));
                self.keep(menu, cx);
                cx.invalidate();
            }
            MenuItem::Action(a) => {
                let on_choose = self.on_choose.clone();
                let origin = self.origin;
                olo_interface::with_window_on(cx.looper(), origin, |cx| on_choose(a.popup_command(), cx));
                self.close_all(cx);
            }
            MenuItem::Submenu(_) => self.open_sub(i, cx),
            _ => {}
        }
    }

    /// Replace one disabled command with its action or submenu when a
    /// worker has the choices. Give the placeholder a unique command and
    /// enough room for the final row. The popup keeps its size.
    pub fn complete_item(&mut self, waiting: &str, item: MenuItem, cx: &mut Cx<Self>) -> bool {
        let Some(i) = self.menu.items.iter().position(|row| matches!(row, MenuItem::Action(a) if !a.enabled && !a.informational && a.command == waiting)) else {
            return false;
        };
        if matches!(&item, MenuItem::Separator) || matches!(&item, MenuItem::Action(a) if a.informational || a.command == waiting) {
            return false;
        }
        self.menu.items[i] = item;
        // The pointer can still be over this row after keyboard navigation.
        // In that case leave the keyboard's selection and submenu alone.
        let under = self.pointer.and_then(|p| self.row_at(p, cx.viewport_size().width));
        if self.selectable(i) && (self.pointer.is_none() || under == Some(i)) {
            self.pending_release = Some(i);
            if under == Some(i) && self.selected.is_none() {
                self.selected = Some(i);
                if matches!(self.menu.items[i], MenuItem::Submenu(_)) {
                    self.open_sub(i, cx);
                }
            }
        }
        cx.invalidate();
        true
    }

    /// The menu as what it was handed to left it: its items' checks,
    /// words and whether they can be chosen. Its rows are the ones it
    /// opened with (a popup is as tall as it opened, and its lit row is
    /// counted among them), so one with other rows is not taken.
    fn keep(&mut self, menu: Menu, cx: &mut WindowCx) {
        let line = |item: &MenuItem| matches!(item, MenuItem::Separator);
        if menu.items.len() == self.menu.items.len() && menu.items.iter().zip(&self.menu.items).all(|(new, old)| line(new) == line(old)) {
            self.menu = menu;
        }
        if self.selected.is_some_and(|i| !self.selectable(i)) {
            self.selected = None;
        }
        if self.sub.is_some_and(|(i, _)| !self.selectable(i)) {
            self.close_sub(cx);
        }
    }

    /// Typing goes to the item whose name starts with what's typed, lit
    /// and not chosen, as a list's rows are gone to: letters typed
    /// within a moment of each other are the start of a name, and the
    /// same letter again is the next item starting with it. Where no
    /// item starts so, nothing moves.
    fn type_to(&mut self, typed: &str) -> bool {
        let names: Vec<SharedString> = (0..self.menu.items.len())
            .map(|i| match &self.menu.items[i] {
                MenuItem::Action(a) if self.selectable(i) => a.label.clone(),
                MenuItem::Submenu(m) if self.selectable(i) => m.title.clone(),
                _ => SharedString::default(),
            })
            .collect();
        let Some(to) = self.typing.typed_start(typed, names.len(), self.selected, |i| names[i].as_ref()) else { return false };
        self.selected = Some(to);
        self.reveal();
        true
    }

    /// Opened from the keyboard, a popup starts on its first available row.
    pub fn select_first(&mut self, cx: &mut Cx<Self>) {
        self.selected = (0..self.menu.items.len()).find(|&i| self.selectable(i));
        self.reveal();
        cx.invalidate();
    }

    fn show_choice(&mut self, command: &str, cx: &mut Cx<Self>) {
        let Some(i) = self.menu.items.iter().position(|row| matches!(row, MenuItem::Submenu(m) if m.contains_opener(command))) else { return };
        self.selected = Some(i);
        self.reveal();
        self.open_sub(i, cx);
        if let Some((_, sub)) = self.sub {
            sub.update(cx, |popup, cx| {
                if popup.menu.opening(command).is_some() {
                    popup.selected = popup.menu.items.iter().position(|row| matches!(row, MenuItem::Action(a) if a.checked && a.enabled)).or_else(|| popup.step(1));
                    popup.reveal();
                    cx.invalidate();
                } else {
                    popup.show_choice(command, cx);
                }
            });
        }
    }

    fn open_sub(&mut self, i: usize, cx: &mut Cx<Self>) {
        if !self.selectable(i) || self.sub.is_some_and(|(s, handle)| s == i && handle.is_open(cx)) {
            return;
        }
        self.close_sub(cx);
        let MenuItem::Submenu(menu) = self.menu.items[i].clone() else { return };
        let row = self.row(i, cx.viewport_size().width);
        let me = LocalWindow::<MenuPopup>::of(cx);
        // Beside the item, its first item level with it (the popup's
        // own pad above its first item: a point less set every submenu's
        // first label a point under its item's, 2 px at 2×; Astra's look
        // at the window menu, 2026-11-20), overlapping this menu's edge.
        let anchor = Bounds { origin: point(row.left(), row.top() - px(self.pitch().pad_points())), size: size(row.size.width - px(2.0), row.size.height) };
        let place = Place { anchor, corner: Corner::TopRight, ..Place::default() };
        let parent = Parent::Menu { popup: me, bar_root: self.bar_root };
        if let Some(handle) = open(cx, menu, place, self.on_choose.clone(), parent, self.origin, None) {
            self.sub = Some((i, handle));
        }
        cx.invalidate();
    }

    fn close_sub(&mut self, cx: &mut WindowCx) {
        if let Some((_, handle)) = self.sub.take() {
            handle.update(cx, |m, cx| m.close(cx));
        }
    }

    /// Closes this menu and its submenus (as a click elsewhere in a
    /// clear layer it popped from: a window's menu).
    pub fn close(&mut self, cx: &mut WindowCx) {
        self.close_sub(cx);
        cx.close_window();
    }

    /// Closes every menu, up to the first.
    fn close_all(&mut self, cx: &mut WindowCx) {
        let parent = self.parent_menu;
        self.close(cx);
        if let Some(parent) = parent {
            parent.update(cx, |m, cx| m.close_all(cx));
        }
    }

    fn enter_submenu(&mut self, i: usize, cx: &mut Cx<Self>) {
        self.open_sub(i, cx);
        if self.bar_root.is_some()
            && let Some((_, sub)) = self.sub
        {
            sub.update(cx, MenuPopup::select_first);
        }
    }

    fn step_bar(&self, by: isize, cx: &mut Cx<Self>) {
        let Some(root) = self.bar_root else { return };
        let origin = self.origin;
        // Closing the chain must reach this popup too. It rejoins the
        // looper's windows when the key handler returns.
        cx.looper().defer(move |looper| {
            olo_interface::with_window_on(looper, origin, |cx| {
                if let Some((i, handle, _)) = cx.window_state::<Bar>().open
                    && handle.id() == root
                {
                    open_from_key(cx, BarKey::Step(i, by));
                }
            });
        });
    }

    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        match e.keystroke.key.as_str() {
            key @ ("down" | "up" | "home" | "end") => {
                self.typing = TypeSelect::default();
                if matches!(key, "home" | "end") {
                    self.selected = None;
                }
                self.selected = self.step(if matches!(key, "down" | "home") { 1 } else { -1 });
                if self.sub.as_ref().is_some_and(|(i, _)| Some(*i) != self.selected) {
                    self.close_sub(cx);
                }
                self.reveal();
            }
            "right" => {
                if let Some(i) = self.selected
                    && matches!(self.menu.items[i], MenuItem::Submenu(_))
                {
                    self.enter_submenu(i, cx);
                } else {
                    self.step_bar(1, cx);
                }
            }
            "left" if self.parent_menu.is_none() && self.bar_root.is_some() => self.step_bar(-1, cx),
            "left" | "escape" => {
                if self.parent_menu.is_some() && !e.is_held && !e.keystroke.modifiers.modified() {
                    self.close_sub(cx);
                    cx.close_submenu();
                } else if self.parent_menu.is_none() && self.bar_root.is_some() && e.keystroke.key == "escape" && !e.is_held && !e.keystroke.modifiers.modified() {
                    self.close_sub(cx);
                    cx.close_returning_text();
                } else {
                    self.close(cx);
                }
                return;
            }
            "enter" | "space" => {
                // (A space that goes on with a name being typed is part
                // of the name: "New P". Any other chooses, as it did.)
                if e.keystroke.key == "space" && self.typing.typing() && self.type_to(" ") {
                    cx.invalidate();
                    return;
                }
                if let Some(i) = self.selected {
                    if matches!(self.menu.items[i], MenuItem::Submenu(_)) && self.selectable(i) {
                        self.enter_submenu(i, cx);
                    } else {
                        self.take(i, cx);
                    }
                }
                return;
            }
            _ => {
                // (With ⌘, Ctrl or Alt a key is a shortcut, which an
                // open menu takes none of.)
                let k = &e.keystroke;
                if k.modifiers.control || k.modifiers.platform || k.modifiers.alt {
                    return;
                }
                let Some(typed) = k.key_char.as_deref().filter(|c| !c.chars().any(char::is_control)) else { return };
                if !self.type_to(typed) {
                    return;
                }
                // (The item typed to is the one lit: a submenu open
                // from another closes, as it does under the pointer.)
                if self.sub.as_ref().is_some_and(|(i, _)| Some(*i) != self.selected) {
                    self.close_sub(cx);
                }
            }
        }
        cx.invalidate();
    }

    fn mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        self.pointer = Some(e.position);
        self.rest_on_arrow(self.arrow_at(e.position), cx);
        let row = self.row_at(e.position, cx.viewport_size().width);
        let over = lit_after(self.selected, row, row.is_some_and(|i| self.selectable(i)));
        if over != self.selected {
            self.selected = over;
            match over {
                Some(i) if matches!(self.menu.items[i], MenuItem::Submenu(_)) => self.open_sub(i, cx),
                _ => self.close_sub(cx),
            }
            cx.invalidate();
        }
    }

    fn wheel(&mut self, e: &ScrollWheelEvent, cx: &mut Cx<Self>) {
        // (Where the wheel turned is where the pointer is: the row lit after
        // it is the row a click there takes.)
        self.pointer = Some(e.position);
        let dy = f32::from(e.delta.pixel_delta(px(ITEM_HEIGHT)).y);
        if self.scroll_to(self.scrolled() - dy) {
            self.follow_pointer(cx);
            cx.invalidate();
        }
    }

    fn mouse_down(&mut self, e: &olo_interface::MouseDownEvent, _: &mut Cx<Self>) {
        self.pointer = Some(e.position);
        self.pending_release = None;
    }

    fn mouse_up(&mut self, e: &MouseUpEvent, cx: &mut Cx<Self>) {
        let pending = self.pending_release.take();
        if let Some(i) = self.row_at(e.position, cx.viewport_size().width)
            && pending != Some(i)
            && matches!(self.menu.items[i], MenuItem::Action(_))
        {
            self.take(i, cx);
        }
    }

    fn paint(&self, g: &mut Painter, b: Bounds<Pixels>) {
        let p = theme::palette();
        if self.pitch().scale != g.scale_factor() {
            // Keep the last page at the bottom. A separator can grow by
            // a pixel and put a scroll arrow over the final choice.
            let at_bottom = self.max_scroll() > 0.0 && self.item_edges().1 == self.ends.get().bottom;
            let ends = ScrollEnds::new(&self.menu, Pitch::at(g.scale_factor()), self.height, self.counts, self.field_lift);
            self.scroll.set(if at_bottom { ends.max_scroll } else { self.scrolled().min(ends.max_scroll) });
            self.ends.set(ends);
        }
        let ScrollEnds { pitch, lift, .. } = self.ends.get();
        let menu = &self.menu;
        let selected = self.selected;
        let open = self.sub.map(|(i, _)| i);
        let (icon_left, label_left) = columns(menu);
        let key_right = ITEM_RIGHT + arrow_column(menu);
        let (top, bottom) = self.item_edges();
        let ground = menu_ground(&p);
        paint_frame(g, b, &p, ground);
        let (detail_pref_w, detail_stat_w) = detail_columns(menu);
        let (left, right) = (b.left() + px(POPUP_BORDER), b.right() - px(POPUP_BORDER));
        // Scrolled: the items between the arrows, each arrow on the
        // menu's ground.
        let pad = pitch.pad_points();
        let items_top = b.top() + px(top);
        let items_bottom = b.top() + px(bottom);
        for (dir, start, end) in [(-1.0f32, pad, top), (1.0, bottom, self.ends.get().bottom)] {
            if end > start {
                let band = Bounds::from_corners(point(left, b.top() + px(start)), point(right, b.top() + px(end)));
                let c = style::snap_centred(g, band.center(), 8.0, 8.0).center();
                let mut path = PathBuilder::fill();
                path.move_to(point(c.x - px(4.5), c.y - px(2.25 * dir)));
                path.line_to(point(c.x + px(4.5), c.y - px(2.25 * dir)));
                path.line_to(point(c.x, c.y + px(2.25 * dir)));
                path.close();
                if let Ok(path) = path.build() {
                    g.paint_path(path, style::c(p.menu_item_text));
                }
                g.agent(agent::Node::button(if dir < 0.0 { crate::words::tr("Scroll Up") } else { crate::words::tr("Scroll Down") }, band));
            }
        }
        let mask = ContentMask { bounds: Bounds::from_corners(point(b.left(), items_top), point(b.right(), items_bottom)) };
        let font = style::ui_font(FontWeight::NORMAL);
        // The selection and the separators run between the frame's inner
        // lines, two lines in on device pixels as the frame is: the raised
        // edge stays whole on all four sides (a bar over the inner lines
        // broke it at the item under the pointer; Gemini 4 Neon's look at
        // the menus, 2026-11-28: "Inset separators inside the 1px inner
        // bevel so the raised frame stays unbroken around all four
        // sides").
        let within = style::inset(g, b, 2.0);
        let disabled = menu_disabled_text(&p, ground);
        g.with_content_mask(Some(mask), |g| {
            for (i, row) in self.rows(b.size.width) {
                let item = &menu.items[i];
                let row = Bounds { origin: row.origin + b.origin, size: row.size };
                let selectable = self.selectable(i);
                let lit = selectable && (selected == Some(i) || open == Some(i));
                let face = Bounds::from_corners(point(within.left(), row.top()), point(within.right(), row.bottom()));
                let text = |enabled: bool| {
                    if !enabled {
                        disabled
                    } else if lit {
                        style::c(p.menu_selected_item_text)
                    } else {
                        style::c(p.menu_item_text)
                    }
                };
                // The mark, icon and triangle follow the capitals.
                let cy = row.center().y - px(lift);
                let caps = style::baseline_at(g, cy, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0);
                let mark_x = row.left() + px(CHECK_MIDDLE);
                match item {
                    MenuItem::Separator => groove(g, within, row, &p, ground),
                    MenuItem::Action(a) => {
                        if lit {
                            style::fill_rect(g, face, style::c(p.menu_selected_background));
                        }
                        let ink = if a.informational { style::secondary_text(&p) } else { text(selectable) };
                        if a.checked {
                            menu_check(g, point(mark_x, caps), ink);
                        } else if a.minimized {
                            diamond(g, Bounds::centered_at(point(mark_x, caps), size(px(9.0), px(9.0))), ink);
                        }
                        if let (Some(left), Some(icon)) = (icon_left, &a.icon) {
                            item_icon(g, row, caps, left, icon, selectable);
                        } else if let (Some(left), Some(color)) = (icon_left, a.swatch) {
                            let r = style::snap_centred(g, point(row.left() + px(left + ICON_SIZE / 2.0), caps), ICON_SIZE - 2.0, ICON_SIZE - 2.0);
                            g.with_element_opacity((!selectable).then_some(110.0 / 255.0), |g| style::paint_swatch(g, r, color, &p));
                        }
                        let mut text_left = label_left;
                        if let Some(tr) = &a.tree {
                            let indent = tr.indent();
                            let guide_c = if lit {
                                style::c(olo_theme::mix(p.menu_selected_item_text, p.menu_selected_background, 0.35))
                            } else if p.mode == olo_theme::ThemeMode::Dark {
                                style::c(olo_theme::mix(ground, p.menu_item_text, 0.34))
                            } else {
                                style::shade(&p, ground, 1.32)
                            };
                            let stem_y = style::snap_coord(g, caps);
                            for offset in tr.guide_offsets() {
                                let gx = style::snap_coord(g, row.left() + px(label_left + offset));
                                style::vline(g, gx, row.top(), row.bottom(), guide_c);
                            }
                            let px_x = style::snap_coord(g, row.left() + px(label_left + indent - TREE_INDENT + 4.0));
                            let end_y = if tr.is_last { stem_y } else { row.bottom() };
                            style::vline(g, px_x, row.top(), end_y, guide_c);
                            let elbow_end = style::snap_coord(g, row.left() + px(label_left + indent - 3.0));
                            style::hline(g, px_x, elbow_end, stem_y, guide_c);
                            text_left += indent;
                        }
                        if let Some(emoji) = &a.window_emoji {
                            let fill = if lit { p.menu_selected_background } else { ground };
                            let centre = point(row.left() + px(text_left + crate::window_emoji::SIDE / 2.0), caps);
                            if crate::window_emoji::paint(g, centre, emoji, crate::window_emoji::SIDE, fill) != crate::window_emoji::Drawn::Missing {
                                text_left += crate::window_emoji::ADVANCE;
                            }
                        }
                        // (A note in the detail size: a look of its own, not
                        // a grey between the items' and a dimmed one's.)
                        let size = if a.informational { style::DETAIL_SIZE } else { style::PLAIN_SIZE };
                        let lines = menu.lines_at(i);
                        if lines.is_empty() {
                            style::label(g, row.left() + px(text_left), cy, style::Align::Left, a.label.clone(), size, font.clone(), ink);
                        } else {
                            for (line, text) in lines.iter().enumerate() {
                                let y = row.top() + px((line as f32 + 0.5) * pitch.item_points() - lift);
                                style::label(g, row.left() + px(text_left), y, style::Align::Left, text.clone(), size, font.clone(), ink);
                            }
                        }
                        let detail = if let Some(keys) = shown_keys(a, selectable) {
                            style::key_combo_column(g, point(row.right() - px(key_right), cy), keys, ink);
                            None
                        } else if let Some(detail) = &a.detail {
                            let base = style::baseline_at(g, cy, style::PLAIN_SIZE);
                            let right_edge = row.right() - px(ITEM_RIGHT);
                            let status_x = right_edge - px(detail_stat_w);
                            if !detail.prefix.is_empty() {
                                let pref_ink = if lit { ink } else { style::secondary_text(&p) };
                                let (x, align, spacing) = if detail_stat_w > 0.0 {
                                    (status_x - px(DETAIL_COL_GAP + detail_pref_w), style::Align::Left, 0.)
                                } else if let Some((left, spacing)) = count_position(g, right_edge, &detail.prefix, &font) {
                                    (left, style::Align::Left, spacing)
                                } else {
                                    (right_edge, style::Align::Right, 0.)
                                };
                                if spacing == 0. {
                                    style::label_on_baseline(g, x, base, align, detail.prefix.clone(), style::SMALL_SIZE, font.clone(), pref_ink);
                                } else {
                                    let middle = base - px(style::SMALL_SIZE * style::CAP_HEIGHT / 2.);
                                    style::label_spaced(g, x, middle, align, detail.prefix.clone(), style::SMALL_SIZE, font.clone(), pref_ink, spacing);
                                }
                            }
                            if let Some((status_txt, tone)) = &detail.status {
                                let status_ink = if lit {
                                    ink
                                } else {
                                    match tone {
                                        DetailTone::Secondary => style::secondary_text(&p),
                                        // Full secondary contrast in light mode so "Done" never reads as disabled at 1×;
                                        // softly muted yet legible in dark mode.
                                        DetailTone::Muted => {
                                            if p.mode == olo_theme::ThemeMode::Dark {
                                                style::c(olo_theme::mix(p.menu_item_text, ground, 0.44))
                                            } else {
                                                style::secondary_text(&p)
                                            }
                                        }
                                        DetailTone::Warning => {
                                            let raw = p.hue(olo_theme::Hue::Orange);
                                            if p.mode == olo_theme::ThemeMode::Dark { style::c(olo_theme::mix(raw, p.panel_text, 0.22)) } else { style::c(olo_theme::mix(raw, p.panel_text, 0.44)) }
                                        }
                                        DetailTone::Error => style::failure_ink(&p, ground),
                                    }
                                };
                                let weight = if matches!(tone, DetailTone::Warning | DetailTone::Error) { FontWeight::BOLD } else { FontWeight::NORMAL };
                                style::label_on_baseline(g, status_x, base, style::Align::Left, status_txt.clone(), style::SMALL_SIZE, style::ui_font(weight), status_ink);
                            }
                            Some(detail.words())
                        } else {
                            None
                        };
                        g.agent(agent::Node {
                            role: if a.heading {
                                "Heading"
                            } else if a.informational {
                                "Label"
                            } else {
                                "MenuItem"
                            },
                            name: Some(a.label.clone()),
                            value: a.swatch_name.clone().or_else(|| a.window_emoji.as_ref().and_then(|e| emojis::get(e)).map(|e| e.name().into())).or_else(|| detail.clone()),
                            detail,
                            bounds: row,
                            enabled: selectable,
                            clickable: selectable,
                            checked: a.checked.then_some(true),
                            selected: Some(lit),
                            minimized: a.minimized,
                            ..Default::default()
                        });
                    }
                    MenuItem::Submenu(m) => {
                        if lit {
                            style::fill_rect(g, face, style::c(p.menu_selected_background));
                        }
                        let ink = text(selectable);
                        if let (Some(left), Some(icon)) = (icon_left, &m.icon) {
                            item_icon(g, row, caps, left, icon, selectable);
                        }
                        style::label(g, row.left() + px(label_left), cy, style::Align::Left, m.title.clone(), style::PLAIN_SIZE, font.clone(), ink);
                        let detail = if let Some(keys) = shown_opener_keys(m, !menu.disabled) {
                            style::key_combo_column(g, point(row.right() - px(key_right), cy), keys, ink);
                            None
                        } else if let Some(detail) = &m.detail {
                            // (Where keys go, as an item's detail is said: quiet, on the label's baseline.)
                            let base = style::baseline_at(g, cy, style::PLAIN_SIZE);
                            let detail_ink = if lit { ink } else { style::secondary_text(&p) };
                            style::label_on_baseline(g, row.right() - px(key_right), base, style::Align::Right, detail.clone(), style::SMALL_SIZE, font.clone(), detail_ink);
                            Some(detail.clone())
                        } else {
                            None
                        };
                        // A triangle pointing right, on the label's line.
                        let tx = row.right() - px(ITEM_RIGHT);
                        let mut path = PathBuilder::fill();
                        path.move_to(point(tx - px(3.0), caps - px(4.0)));
                        path.line_to(point(tx + px(1.0), caps));
                        path.line_to(point(tx - px(3.0), caps + px(4.0)));
                        path.close();
                        if let Ok(path) = path.build() {
                            g.paint_path(path, ink);
                        }
                        g.agent(agent::Node {
                            role: "MenuItem",
                            name: Some(SharedString::from(m.title.clone())),
                            value: detail.clone(),
                            detail,
                            bounds: row,
                            enabled: selectable,
                            clickable: selectable,
                            selected: Some(lit),
                            ..Default::default()
                        });
                    }
                }
            }
        });
    }
}

/// A popup menu's ground: a step lighter than the window it opens over,
/// in both looks, so it reads as lifted off what's under it, not a patch
/// of it (Opus 5.5's looks: "the menu is the same colour as the sidebar,
/// or within a shade of it in dark … Give menus their own background
/// colour one step lighter than the panel in both themes", 2026-11-27;
/// "a fill one step lighter than the panel", 2026-11-28).
pub(crate) fn menu_ground(p: &olo_theme::Palette) -> olo_theme::Rgba {
    if p.mode == olo_theme::ThemeMode::Dark { olo_theme::mix(p.menu_background, p.menu_item_text, 0.06) } else { olo_theme::mix(p.menu_background, olo_theme::WHITE, LIGHT_GROUND) }
}

/// How far a light look's menu ground is towards white from the panel's.
const LIGHT_GROUND: f32 = 0.35;
/// How dark a light look's far inner line is against the menu's ground.
const LIGHT_FAR_EDGE: f32 = 1.12;

/// What a menu's item that can't be chosen says in: as far towards the
/// menu's own ground as a disabled control is faded, as `disabled_text`
/// is towards the panel's (on the lighter ground the panel's grey stood
/// a step fainter in the dark look).
fn menu_disabled_text(p: &olo_theme::Palette, ground: olo_theme::Rgba) -> Hsla {
    style::c(olo_theme::mix(p.menu_item_text, ground, 1.0 - olo_interface::DISABLED_OPACITY))
}

/// A popup's frame filling `b`, as BeOS raised one: its ground, an outer
/// line in the window frame's dark role, and inside it a light line on
/// the top and left and a shade on the bottom and right. In a dark look
/// the far line is a dimmer light, not a shade: next to the nearly black
/// outline a darker line is no edge at all (1.2 to 1 against a dark
/// panel), and a menu's right side and foot ran into what was under them
/// (Opus 5.5 on Token Manager, 2026-11-25). The near lines own the corners.
pub(crate) fn paint_frame(g: &mut Painter, b: Bounds<Pixels>, p: &olo_theme::Palette, ground: olo_theme::Rgba) {
    style::fill_rect(g, b, style::c(ground));
    style::frame_rect(g, b, style::c(p.frame_focused[0]));
    let lined = style::inset(g, b, 1.0);
    let far = if p.mode == olo_theme::ThemeMode::Dark { style::c(olo_theme::mix(ground, p.shine, FAR_EDGE)) } else { style::tint(ground, LIGHT_FAR_EDGE) };
    style::hline_above(g, lined.left(), lined.right(), lined.bottom(), far);
    style::vline_left_of(g, lined.right(), lined.top(), lined.bottom(), far);
    style::hline(g, lined.left(), lined.right(), lined.top(), style::c(p.shine));
    style::vline(g, lined.left(), lined.top(), lined.bottom(), style::c(p.shine));
}

/// A separator's groove across `row` (its device pixels), from the
/// frame's inner line to its inner line (`within`): a shade line over a
/// light one, the two in the row's middle as its pixels allow, at the
/// same place in every separator's row (they are all as many pixels
/// tall: [`Pitch`]).
fn groove(g: &mut Painter, within: Bounds<Pixels>, row: Bounds<Pixels>, p: &olo_theme::Palette, ground: olo_theme::Rgba) {
    let s = g.scale_factor();
    let line = style::hairline(g);
    let (top, tall) = ((f32::from(row.top()) * s).round(), (f32::from(row.size.height) * s).round());
    let y = px((top + ((tall - 2.0 * f32::from(line) * s) / 2.0).round()) / s);
    style::hline(g, within.left(), within.right(), y, style::shade(p, ground, 1.16));
    style::hline(g, within.left(), within.right(), y + line, style::c(p.shine));
}

/// A menu item's check mark, its ink centred on `at` (the check column's
/// middle, the label's capitals' middle) and as tall as the capitals:
/// BeOS's stroke down and up, its foot's point on the label's baseline
/// rather than a point and more under it (Gemini's look at the kit's
/// menus: "Checkmarks hang below the label baselines … its bottom vertex
/// drops about 1.5–2 logical px below the text baseline"). The path is
/// 8 × 7; its ink, with the stroke's square ends and the foot's mitre,
/// reaches 0.60 left of it and 0.65 right, 0.46 over it and 1.29 under
/// (lyon's mitred 1.6-point stroke), so centred it is moved by half the
/// difference.
pub(crate) fn menu_check(g: &mut Painter, at: Point<Pixels>, ink: Hsla) {
    const W: f32 = 8.0;
    const H: f32 = 7.0;
    let origin = point(at.x - px((W + 0.65 - 0.60) / 2.0), at.y - px((H + 1.29 - 0.46) / 2.0));
    check_mark(g, Bounds { origin, size: size(px(W), px(H)) }, ink);
}

impl View for MenuPopup {
    type Message = PopupMessage;

    fn message(&mut self, message: PopupMessage, cx: &mut Cx<Self>) {
        match message {
            PopupMessage::Tick => {
                let Some((dir, _, last)) = self.scrolling.as_mut() else { return };
                let now = Instant::now();
                let step = ARROW_SPEED * (now - *last).as_secs_f32();
                *last = now;
                let dir = *dir;
                if self.scroll_to(self.scrolled() + dir * step) {
                    self.follow_pointer(cx);
                    cx.invalidate();
                } else if let Some((_, timer, _)) = self.scrolling.take() {
                    cx.looper().cancel(timer);
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
            .on_scroll_wheel(cx.listener(Self::wheel))
            .child(cx.canvas(Self::paint).size_full())
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.close_sub(cx);
        if let Some((_, timer, _)) = self.scrolling.take() {
            cx.looper().cancel(timer);
        }
        // Whoever opened it hears, once this is over.
        if let Some(on_close) = self.on_close.take() {
            let origin = self.origin;
            cx.looper().defer(move |looper| {
                olo_interface::with_window_on(looper, origin, |cx| on_close(cx));
            });
        }
    }
}

/// A minimized window's mark: a hollow diamond, its middle on the
/// device grid, a line 1.2 points wide.
pub fn diamond(g: &mut Painter, r: Bounds<Pixels>, color: Hsla) {
    let m = style::snap_centred(g, r.center(), 8.0, 8.0).center();
    let h = f32::from(r.size.width.min(r.size.height)) / 2.0 - 0.5;
    let mut path = PathBuilder::stroke(px(1.2));
    path.move_to(point(m.x, m.y - px(h)));
    path.line_to(point(m.x + px(h), m.y));
    path.line_to(point(m.x, m.y + px(h)));
    path.line_to(point(m.x - px(h), m.y));
    path.close();
    if let Ok(path) = path.build() {
        g.paint_path(path, color);
    }
}

// ---- the menu bar ----------------------------------------------------------

/// As tall as a tab strip's row and a pane's head, so the chrome under it
/// keeps one rhythm.
pub const BAR_HEIGHT: f32 = crate::metrics::MENU_BAR_HEIGHT;
const BAR_PAD: f32 = 8.0;

/// The open title and the room the window gave its menu bar.
#[derive(Default)]
struct BarShared {
    open: Cell<Option<usize>>,
    bounds: Cell<Option<Bounds<Pixels>>>,
}

/// A window's menu bar, as the kit keeps it with the window: its menus
/// (keys resolved), where commands go, which menu is open.
struct Bar {
    menus: Vec<Menu>,
    on_command: OnChoose,
    /// The menu open, its popup, and its title (in the window).
    open: Option<(usize, LocalWindow<MenuPopup>, Bounds<Pixels>)>,
    /// The open menu's title was pressed since it opened: the next press
    /// there puts it away (one that slid open stays for its press, as on
    /// BeOS).
    pressed: bool,
    /// The menu the press now under way put away (`press_in`), so a
    /// press on its own title doesn't open it again.
    closed: Option<usize>,
    shared: Rc<BarShared>,
    /// The bar's element, to draw again when the open menu changes.
    node: Option<NodeRef>,
    /// Its keys are a terminal-style window's ([`MenuBar::raw`]).
    raw: bool,
    /// The menus as things are now, asked of the window's view
    /// ([`MenuBar::of`]).
    now: Option<MenusNow>,
    /// Extra commands for the palette and agents ([`offer_context`]).
    context: Option<Box<ContextMenus>>,
    /// The titles the frame last drew pinned (`pinned_bar`): menus said
    /// again with other titles, however they came (its view's body, or
    /// asked for as they're used, `menus_now`), are told it.
    drawn: Vec<SharedString>,
    /// Held by each bar its view makes, in what the window shows: none
    /// left, the view makes no bar any more, and the window has none (its
    /// last menus were kept, pinned and their keys taken: Astra's review,
    /// 2026-11-29).
    made: Rc<()>,
    /// The chord the menus were said for as it came (`chord_coming`),
    /// until it has gone where it goes: the frame's own lookup for it
    /// needn't say them again.
    said_for: Option<olo_interface::Keystroke>,
}

impl Bar {
    /// Whether the window has a bar now: menus its view makes a bar of.
    fn here(&self) -> bool {
        !self.menus.is_empty() && Rc::strong_count(&self.made) > 1
    }

    /// Whether the frame's pinned bar shows other titles than its menus'
    /// now.
    fn drawn_otherwise(&self) -> bool {
        self.drawn.len() != self.menus.len() || self.drawn.iter().zip(&self.menus).any(|(was, now)| *was != now.title)
    }
}

/// A window's menus as its view would say them now (None: the view is
/// busy or gone).
type MenusNow = Rc<dyn Fn(&mut WindowCx) -> Option<Vec<Menu>>>;

impl Default for Bar {
    fn default() -> Bar {
        Bar {
            menus: Vec::new(),
            on_command: Rc::new(on_command),
            open: None,
            pressed: false,
            closed: None,
            shared: Rc::default(),
            node: None,
            raw: false,
            now: None,
            context: None,
            drawn: Vec::new(),
            made: Rc::default(),
            said_for: None,
        }
    }
}

fn repaint_bar(cx: &mut WindowCx) {
    let repainted = match cx.window_state::<Bar>().node {
        Some(node) => cx.repaint_node(node),
        None => false,
    };
    // (Its element not known (no pointer on it yet: a menu opened by its
    // title, `open_bar_menu_titled`), or gone: the bar said again, its
    // look with the open title in it. Opened so, the title stayed unlit:
    // review of the menus, 2026-11-28.)
    if !repainted {
        cx.send_root::<crate::app::Frame>(crate::app::FrameMessage::BarOpened);
    }
}

/// BMenuBar: the window's menus across its top (the menu colour, a light
/// top and left edge, a dark line under it; the open menu's title in the
/// selection colours). A press on a title opens its menu as a popup
/// under it; with one open, the pointer sliding across the bar opens the
/// others; a press on the open title puts it away. The menus' keys come
/// from the keyboard profile ([`resolve`]), and the window takes them
/// when nothing in it did (a text field's ⌘C is its own). Agents read
/// each title (`MenuBarItem`), and the command palette finds the
/// commands.
pub struct MenuBar {
    titles: Vec<(SharedString, f32)>,
    shared: Rc<BarShared>,
    /// The window's frame draws it, over what it scrolls (`BarPinned`):
    /// here, nothing.
    pinned: bool,
    /// The window's `Bar::made`, for a bar its view makes (not the
    /// frame's pinned copy): held while it's in what the window shows.
    made: Option<BarHeld>,
}

/// A bar its view made, held in what the window shows: the last let go
/// (the view made no bar this time), the window's frame is told, so a
/// bar it pins goes too (`Bar::here`).
struct BarHeld {
    made: Rc<()>,
    looper: olo_interface::LooperHandle,
    window: olo_interface::WindowId,
}

impl Drop for BarHeld {
    fn drop(&mut self) {
        // (The window's own and this one: no other bar of its view's.)
        if Rc::strong_count(&self.made) == 2 {
            let window = self.window;
            self.looper.post(move |looper| {
                olo_interface::with_window_on(looper, window, |cx| cx.send_root::<crate::app::Frame>(crate::app::FrameMessage::BarChanged));
            });
        }
    }
}

/// The window's bar is drawn by its frame, pinned over what the frame
/// scrolls (a window that follows what it shows, held shorter than that:
/// a tile), and the bar its view says is nothing there. Scrolled with the
/// rest, a window's bar went up out of sight with it, its scroll bar
/// starting level with File and Edit ("No native window does this":
/// Opus 5.5's look at Speed Test in a tile, 2026-11-28).
#[derive(Default)]
pub(crate) struct BarPinned(pub bool);

/// Whether the window has a menu bar (its view said one), as last said.
pub(crate) fn has_bar(cx: &mut WindowCx) -> bool {
    cx.window_state::<Bar>().here()
}

/// The window's bar as its frame pins it over what it scrolls
/// ([`BarPinned`]): its menus as its view last said them. None for a
/// window without one.
pub(crate) fn pinned_bar(cx: &mut WindowCx) -> Option<MenuBar> {
    let bar = cx.window_state::<Bar>();
    if !bar.here() {
        return None;
    }
    bar.drawn = bar.menus.iter().map(|m| m.title.clone()).collect();
    Some(MenuBar { titles: bar_titles(&bar.menus), shared: bar.shared.clone(), pinned: false, made: None })
}

/// A bar's titles, each with its width there.
fn bar_titles(menus: &[Menu]) -> Vec<(SharedString, f32)> {
    let font = style::ui_font(FontWeight::NORMAL);
    menus.iter().map(|m| (m.title.clone(), f32::from(style::text_width(m.title.clone(), style::PLAIN_SIZE, font.clone())) + 2.0 * BAR_PAD)).collect()
}

impl MenuBar {
    /// The menus of the window whose view is `view`, across its top:
    /// `menus` says them from the view, now as its body runs **and again
    /// whenever they're used** (a key that may be an item's, a menu
    /// opening, the command palette or an agent asking), as BeOS's
    /// `MenusBeginning` let a window bring its menus up to date before
    /// they showed or a shortcut was looked up. So an item's `enabled`,
    /// its check or its label can go by anything the view can read, a
    /// child view's state too, and is right when it matters without the
    /// view having to be told to say its body again. What's chosen or
    /// pressed goes to the window's own view (`View::command`).
    ///
    /// **Every window's bar is made so** (the window review says where
    /// one isn't). A bar from [`MenuBar::new`] had its menus as the
    /// window's last body left them, and an item that was off then has
    /// no shortcut: Viewer's Find Again and Find Previous go by what its
    /// preview, a view of its own, has found, the window's body didn't
    /// run as that changed, and ⌘G did nothing (Ben, 2026-11-17: "in
    /// viewer find again and find previous shortcuts don't work").
    pub fn of<V: olo_interface::View>(view: &mut V, cx: &mut olo_interface::Cx<V>, menus: impl Fn(&mut V, &mut olo_interface::Cx<V>) -> Vec<Menu> + 'static) -> MenuBar {
        let said = menus(view, cx);
        Self::said(cx, said, menus, on_command, false)
    }

    /// [`MenuBar::of`] with the menus as they are now already made
    /// (`said`: a body that made them for something else too, or that
    /// holds what `menus` would take), what's chosen going to
    /// `on_command` in the window ([`on_command`]: its own view); `raw`
    /// for a terminal-style window ([`MenuBar::raw`]).
    pub fn said<V: olo_interface::View>(
        cx: &mut olo_interface::Cx<V>,
        said: Vec<Menu>,
        menus: impl Fn(&mut V, &mut olo_interface::Cx<V>) -> Vec<Menu> + 'static,
        on_command: impl Fn(&str, &mut WindowCx) + 'static,
        raw: bool,
    ) -> MenuBar {
        let ask = cx.asks(move |v: &mut V, _: &(), cx: &mut olo_interface::Cx<V>| menus(v, cx));
        Self::asked(cx, said, move |cx| ask(&(), cx), on_command, raw)
    }

    /// [`MenuBar::said`] for a window whose menus aren't its view's to
    /// say (an app that keeps its windows' state itself, as Terminal):
    /// `now` says them as things are, or None where it can't just then
    /// (what it would read is in use), and they stay as last said.
    pub fn asked(cx: &mut WindowCx, said: Vec<Menu>, now: impl Fn(&mut WindowCx) -> Option<Vec<Menu>> + 'static, on_command: impl Fn(&str, &mut WindowCx) + 'static, raw: bool) -> MenuBar {
        let bar = Self::with(cx, said, on_command, raw);
        cx.window_state::<Bar>().now = Some(Rc::new(now));
        bar
    }

    /// A bar whose `menus` never change (no item of theirs goes on or
    /// off, is checked or named by anything): said once, the same
    /// whenever they're used.
    pub fn fixed(cx: &mut WindowCx, menus: Vec<Menu>) -> MenuBar {
        let again = menus.clone();
        Self::asked(cx, menus, move |_| Some(again.clone()), on_command, false)
    }

    /// `menus` across the top of the window `cx` is, as they are now and
    /// until its body runs again ([`MenuBar::of`] keeps them current:
    /// use that); what's chosen or pressed goes to the window's own view
    /// (`View::command`).
    pub fn new(cx: &mut WindowCx, menus: Vec<Menu>) -> MenuBar {
        Self::with(cx, menus, on_command, false)
    }

    /// For a terminal-style window (one of app_server's `terminal_apps`,
    /// whose command key arrives with Shift: ⌘C as Ctrl+Shift+C): its keys
    /// as they're pressed there ([`resolve`]).
    pub fn raw(cx: &mut WindowCx, menus: Vec<Menu>) -> MenuBar {
        Self::with(cx, menus, on_command, true)
    }

    /// [`MenuBar::new`], what's chosen going to `on_command` in the
    /// window.
    pub fn with(cx: &mut WindowCx, mut menus: Vec<Menu>, on_command: impl Fn(&str, &mut WindowCx) + 'static, raw: bool) -> MenuBar {
        resolve(&mut menus, raw);
        if menus.iter().any(|m| m.find_action("quit").is_some()) {
            QUITS.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        crate::app_menu::note_bar(&menus);
        let titles = bar_titles(&menus);
        let pinned = cx.window_state::<BarPinned>().0;
        let (looper, window) = (cx.looper().handle(), cx.window_id());
        let bar = replace_bar(cx, menus);
        // (Pinned, the frame draws the bar from the titles it last drew:
        // other titles, or none, are told it, or the old Edit opened the
        // new View by its place: Astra's and Neon's reviews, 2026-11-28.
        // Held against what it drew, not the menus last said, which an
        // on-demand saying may have changed already: 2026-11-29.)
        let retitled = pinned && bar.drawn_otherwise();
        let made = bar.made.clone();
        let held = BarHeld { made, looper, window };
        bar.raw = raw;
        bar.now = None;
        if let Some(context) = &mut bar.context {
            context.now = None;
        }
        // (The kit's own first: About, Keyboard Shortcuts, settings.)
        bar.on_command = Rc::new(move |command: &str, cx: &mut WindowCx| {
            if !crate::app_menu::run(command, cx) {
                on_command(command, cx);
            }
        });
        let shared = bar.shared.clone();
        if retitled {
            cx.send_root::<crate::app::Frame>(crate::app::FrameMessage::BarChanged);
        }
        MenuBar { titles, shared, pinned, made: Some(held) }
    }
}

struct MenusCurrent {
    bar: bool,
    offered: bool,
}

/// The window's bar's menus as things are now, said outside its body and
/// without drawing it: BeOS's `MenusBeginning`, for a view that looks a
/// shortcut up itself ([`shortcut_command`]). A bar's menus are as the
/// window's last body left them, and an item that's off has no
/// shortcut, so its keystroke goes on to whatever takes it next. Where
/// an item's `enabled` goes by something that may have changed a moment
/// ago (Terminal's Copy, by a selection just made), asking for the
/// window's body isn't soon enough on a busy computer: say the menus
/// first, then look. The bar's titles are as they were.
// If focus changed hosts between two presses, a command in the new bar
// may have the same name but act on a different object.
fn replace_bar<'a>(cx: &'a mut WindowCx, menus: Vec<Menu>) -> &'a mut Bar {
    if command_profile(&cx.window_state::<Bar>().menus) != command_profile(&menus) {
        crate::chord::cancel(cx);
    }
    let bar = cx.window_state::<Bar>();
    bar.menus = menus;
    bar
}

/// The bar's menus brought up to date, where its window says them on
/// demand ([`MenuBar::of`]): before a key is looked up in them, one
/// opens, or they're told to the palette or an agent.
fn menus_now(cx: &mut WindowCx) -> MenusCurrent {
    let in_use = cx.view_in_use();
    let bar = cx.window_state::<Bar>();
    // (A view that makes no bar any more: none, its keys not taken.)
    if !bar.menus.is_empty() && !bar.here() {
        replace_bar(cx, Vec::new()).now = None;
    }
    let bar = cx.window_state::<Bar>();
    // (Never while one of the window's views is in use: they're as last
    // said then. A view's menus may read the very view whose handler
    // asks, taken out of the window while it runs, and reading it ended
    // the window's thread: any chord pressed in Olo Agent Armada's
    // terminal, whose Agent menu read the terminal's lock, 2026-12-10. A
    // chord's are said as it comes, before anything has it:
    // `chord_coming`.)
    if in_use {
        let bar = bar.now.is_none();
        return MenusCurrent { bar, offered: cx.window_state::<Offered>().1.is_none() };
    }
    let mut current = MenusCurrent { bar: bar.now.is_none(), offered: true };
    if let (Some(now), raw) = (bar.now.clone(), bar.raw)
        && let Some(mut menus) = now(cx)
    {
        current.bar = true;
        resolve(&mut menus, raw);
        let pinned = cx.window_state::<BarPinned>().0;
        let bar = replace_bar(cx, menus);
        // (Other titles while pinned: the frame draws them.)
        if pinned && bar.drawn_otherwise() {
            cx.send_root::<crate::app::Frame>(crate::app::FrameMessage::BarChanged);
        }
    }
    // (And what a window offers without a bar: `offer`.)
    if let Some(now) = cx.window_state::<Offered>().1.clone() {
        current.offered = false;
        if let Some(mut menus) = now(cx) {
            current.offered = true;
            resolve(&mut menus, olo_kit_base::keys::terminal_app());
            cx.window_state::<Offered>().0 = menus;
        }
    }
    current
}

/// Whether the window keeps its menus current ([`MenuBar::of`],
/// [`offer`]); true for a window with none. For the window review.
pub(crate) fn bar_is_current(cx: &mut WindowCx) -> bool {
    let bar = cx.window_state::<Bar>();
    if !(bar.menus.is_empty() || bar.now.is_some()) {
        return false;
    }
    let offered = cx.window_state::<Offered>();
    offered.0.is_empty() || offered.1.is_some()
}

pub fn menus_beginning(cx: &mut WindowCx, mut menus: Vec<Menu>) {
    let pinned = cx.window_state::<BarPinned>().0;
    resolve(&mut menus, cx.window_state::<Bar>().raw);
    let bar = replace_bar(cx, menus);
    // (Other titles while pinned: the frame draws them.)
    if pinned && bar.drawn_otherwise() {
        cx.send_root::<crate::app::Frame>(crate::app::FrameMessage::BarChanged);
    }
}

/// The » title's width: what doesn't fit a bar is in its menu.
const MORE_TITLE: f32 = 16.0 + 2.0 * BAR_PAD;

/// Where each title is in a bar at `b`, as many as fit; where they
/// don't all fit, the » title after them, whose menu has the rest (as
/// Qt's menu bar's extension, and the toolbar's »: a window tiled narrow
/// keeps every menu), and the first of those (the » title's index).
fn title_rects(titles: &[(SharedString, f32)], b: Bounds<Pixels>) -> (Vec<Bounds<Pixels>>, Option<usize>) {
    // The first title's text lines up with the window's content.
    let start = f32::from(b.left()) + olo_kit_base::metrics::WINDOW_INSET - BAR_PAD;
    let room = f32::from(b.right()) - start;
    let mut fit = titles.len();
    if titles.iter().map(|(_, w)| w).sum::<f32>() > room {
        let mut used = MORE_TITLE;
        fit = titles
            .iter()
            .take_while(|(_, w)| {
                used += w;
                used <= room
            })
            .count();
    }
    let mut x = start;
    let mut at = |w: f32| {
        let r = Bounds { origin: point(px(x), b.top() + px(1.0)), size: size(px(w), px(BAR_HEIGHT - 2.0)) };
        x += w;
        r
    };
    let mut rects: Vec<Bounds<Pixels>> = titles[..fit].iter().map(|(_, w)| at(*w)).collect();
    let more = (fit < titles.len()).then(|| {
        rects.push(at(MORE_TITLE));
        fit
    });
    (rects, more)
}

/// The window's menu bar's command for `k` (Frame takes the keys nothing
/// else in the window did), and where to send it. A window with no bar:
/// the command of the menus it offers without one ([`set_menus`]), which
/// goes to its own view.
pub(crate) fn bar_shortcut(cx: &mut WindowCx, k: &olo_interface::Keystroke) -> Option<(TerminalShortcut, OnChoose)> {
    // (A chord's were said as it came: `chord_coming`.)
    if cx.window_state::<Bar>().said_for.as_ref() != Some(k) {
        menus_now(cx);
    }
    let held = cx.terminal_command_modifiers().filter(|_| k.modifiers.control && olo_kit_base::keys::command_key() && olo_interface::right_control_held());
    let extra_control = keys::extra_control(cx, k);
    let bar = cx.window_state::<Bar>();
    if !bar.menus.is_empty() {
        let choice = match held.filter(|_| bar.raw) {
            Some((control, shift)) => terminal_press(&bar.menus, k, control, shift)?,
            None => window_shortcut(&bar.menus, k, extra_control && !bar.raw)?,
        };
        return Some((choice, bar.on_command.clone()));
    }
    let choice = window_shortcut(&cx.window_state::<Offered>().0, k, extra_control && !olo_kit_base::keys::terminal_app())?;
    Some((choice, Rc::new(on_command)))
}

/// A key coming to the window, heard by its frame before anything in it
/// (`capture_key_down`): a chord (Ctrl, the command key, Alt or Super
/// held), which may be an item's, has the bar's menus said now, while
/// none of the window's views is in use, as a BeOS window called
/// `MenusBeginning` before it looked a shortcut up. A view that looks a
/// chord up itself ([`shortcut_command`]: a terminal, whose program has
/// the chords the bar hasn't) finds them as things are, and its window's
/// menus are never said from inside it.
pub(crate) fn chord_coming(event: &KeyDownEvent, cx: &mut WindowCx) {
    let k = &event.keystroke;
    let m = &k.modifiers;
    let local = crate::chord::local();
    let waiting = local && crate::chord::waiting(cx);
    if !(m.control || m.alt || m.platform || waiting || (local && olo_protocol::shortcuts::assignable_alone(cx.physical_keycode().unwrap_or_else(|| crate::keys::evdev(&k.key))))) {
        return;
    }
    menus_now(cx);
    // A refresh can change the destination. Never type the second
    // key into the new one.
    if waiting && !crate::chord::waiting(cx) {
        cx.capture_press(event);
        return;
    }
    if local && crate::chord::press(event, cx) {
        return;
    }
    cx.window_state::<Bar>().said_for = Some(k.clone());
    // (For this chord alone: forgotten once it has gone where it goes.)
    let window = cx.window_id();
    cx.looper().defer(move |looper| {
        olo_interface::with_window_on(looper, window, |cx| cx.window_state::<Bar>().said_for = None);
    });
}

/// Scope two-step shortcuts to the current destination. Pass None while
/// sending keys to another computer. The standalone hint starts at `top`.
pub fn chord_context(cx: &mut WindowCx, destination: Option<u64>, top: f32) {
    crate::chord::context(cx, destination, top);
}

pub(crate) fn chord_bar<'a>(cx: &'a mut WindowCx) -> Option<(&'a [Menu], bool, &'a OnChoose)> {
    let bar = cx.window_state::<Bar>();
    (bar.open.is_none() && !bar.menus.is_empty()).then_some((&bar.menus, bar.raw, &bar.on_command))
}

/// Some window of this app has Quit in its menu bar: the app can be quit
/// from its menus, so ⌘Q quits it from a window with none of its own
/// too (a dialog, a form), as BeOS's Alt+Q went to the app from any of
/// its windows. Not an app with no bar that quits (Deskbar, the login
/// screen, an agent-only Passwords): ⌘Q in one of its windows is
/// nothing, as before.
static QUITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this app can be quit from its menus ([`QUITS`]).
pub fn app_quits() -> bool {
    QUITS.load(std::sync::atomic::Ordering::Relaxed)
}

static QUIT_SHORTCUT: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Register once at startup to handle Quit in windows without their own
/// Quit menu item. The handler runs on the window's looper. A resident
/// app can close its windows here and keep serving requests.
pub fn on_quit_shortcut(quit: fn()) {
    QUIT_SHORTCUT.set(quit).expect("Quit shortcut already registered");
}

pub(crate) fn quit_from_shortcut() {
    if let Some(quit) = QUIT_SHORTCUT.get() {
        quit();
    } else {
        // Ask as Deskbar does so a document can still refuse to close.
        crate::proxy().send(crate::roster::QuitAsked);
    }
}

/// The command of the window's menu bar that keystroke `k` chooses, if
/// any (for a view that takes the keys for itself, to let one through).
/// From a view's key handler, the menus are as they were said as the
/// chord came (`chord_coming`), before the view had it: they're never
/// said from inside a view, whose menus may read that very view.
pub fn shortcut_command(cx: &mut WindowCx, k: &olo_interface::Keystroke) -> Option<String> {
    match terminal_shortcut(cx, k)? {
        TerminalShortcut::Command(command) => Some(command),
        TerminalShortcut::DisabledPair => None,
    }
}

/// A terminal also needs to know when neither the app nor the shell
/// should receive the shortcut.
pub fn terminal_shortcut(cx: &mut WindowCx, k: &olo_interface::Keystroke) -> Option<TerminalShortcut> {
    bar_shortcut(cx, k).map(|(choice, _)| choice)
}

/// The window's bar's menus, as its last body said them (none without a
/// bar): what the window review checks (`app_menu::review`).
pub(crate) fn bar_menus(cx: &mut WindowCx) -> Vec<Menu> {
    menus_now(cx);
    cx.window_state::<Bar>().menus.clone()
}

/// The palette and agents see the bar and its context commands.
/// A window without a bar uses [`set_menus`] or [`offer`].
pub(crate) fn window_menus(cx: &mut WindowCx) -> Vec<Menu> {
    let current = menus_now(cx);
    let bar = cx.window_state::<Bar>();
    let has_context = bar.context.is_some();
    let (mut menus, current) = if bar.menus.is_empty() { (cx.window_state::<Offered>().0.clone(), current.offered) } else { (bar.menus.clone(), current.bar) };
    if current
        && has_context
        && let Some(extra) = context_now(cx)
    {
        menus.extend(extra);
    }
    menus
}

/// Refresh the menu before choosing an item through the commands socket.
pub(crate) fn invocation_refusal(cx: &mut WindowCx, command: &str) -> Option<olo_kit_base::commands::InvocationResult> {
    use olo_kit_base::commands::InvocationResult;

    let current = menus_now(cx);
    let bar = cx.window_state::<Bar>();
    let has_context = bar.context.is_some();
    let (menus, current) = if bar.menus.is_empty() { (&cx.window_state::<Offered>().0, current.offered) } else { (&bar.menus, current.bar) };
    let mut found = false;
    for m in menus {
        if let Some(enabled) = m.command_enabled(command, true) {
            if !current {
                return Some(InvocationResult::MenusUnavailable);
            }
            if enabled {
                return None;
            }
            found = true;
        }
    }
    if found || !has_context {
        return found.then_some(InvocationResult::Disabled);
    }
    let extra = if current { context_now(cx) } else { None };
    if let Some(menus) = &extra
        && menus.iter().any(|m| m.command_enabled(command, true) == Some(true))
    {
        return None;
    }
    let context = cx.window_state::<Bar>().context.as_ref()?;
    context.known.contains(command).then_some(if extra.is_some() { InvocationResult::Disabled } else { InvocationResult::MenusUnavailable })
}

/// Call after building a [`MenuBar`] or calling [`offer`] in [`View::body`].
/// The palette and agents can choose these commands through [`View::command`].
/// Their titles and shortcuts stay out of the bar.
///
/// Use command names distinct from the bar's. The window asks for the
/// menus again before listing or choosing an item. Return an empty list
/// when none apply. The window remembers the names until it closes so a
/// choice from an earlier list can no longer run once its item disappears.
pub fn offer_context<V: View>(view: &mut V, cx: &mut Cx<V>, menus: impl Fn(&mut V, &mut Cx<V>) -> Vec<Menu> + 'static) {
    let said = menus(view, cx);
    let ask = cx.asks(move |v: &mut V, _: &(), cx: &mut Cx<V>| menus(v, cx));
    let bar = cx.window_state::<Bar>();
    let on_bar = bar.here();
    let context = bar.context.get_or_insert_default();
    context.on_bar = on_bar;
    context.remember(&said);
    context.now = Some(Rc::new(move |cx| ask(&(), cx)));
}

#[derive(Default)]
struct ContextMenus {
    // A former bar can leave its callbacks in this window. Its commands
    // stop being available as soon as the bar leaves the view hierarchy.
    on_bar: bool,
    now: Option<MenusNow>,
    // The kit still passes unlisted commands to the app. Keep the
    // names so a removed item can't become an unlisted command.
    known: std::collections::HashSet<SharedString>,
}

impl ContextMenus {
    fn remember(&mut self, menus: &[Menu]) {
        for menu in menus {
            for item in &menu.items {
                match item {
                    MenuItem::Action(a) if !a.informational => {
                        self.known.insert(a.command.clone());
                    }
                    MenuItem::Submenu(m) => {
                        if let Some(opener) = &m.opener {
                            self.known.insert(opener.command.into());
                        }
                        self.remember(std::slice::from_ref(m));
                    }
                    _ => {}
                }
            }
        }
    }
}

fn context_now(cx: &mut WindowCx) -> Option<Vec<Menu>> {
    if cx.view_in_use() {
        return None;
    }
    let bar = cx.window_state::<Bar>();
    let context = bar.context.as_ref()?;
    if context.on_bar != bar.here() {
        return None;
    }
    let now = context.now.clone()?;
    let menus = now(cx)?;
    let context = cx.window_state::<Bar>().context.as_mut()?;
    context.remember(&menus);
    Some(menus)
}

/// The menus a window with no menu bar offers the command palette and
/// agents (a calculator's context menu, Quick Look's Copy): said as its
/// view says what it shows. Their commands go to the window's own view
/// (`View::command`), and their items have their keys as a bar's do
/// ([`resolve`]): pressed where nothing else in the window took them,
/// they choose the item (a window with no bar had no keys at all: ⌘C did
/// nothing in Tracker's Quick Look, Ben, 2026-11-16).
pub fn set_menus(cx: &mut WindowCx, mut menus: Vec<Menu>) {
    resolve(&mut menus, false);
    replace_offer(cx, Offered(menus, None));
}

/// [`set_menus`], the menus said from the window's view now and again
/// whenever they're used (a key that may be an item's, the palette or an
/// agent asking), as [`MenuBar::of`] keeps a bar's: every window that
/// offers menus without a bar says them so. (Quick Look's Find Again
/// went by what its preview, a view of its own, had found, and was as
/// its body last left it.)
pub fn offer<V: olo_interface::View>(view: &mut V, cx: &mut olo_interface::Cx<V>, menus: impl Fn(&mut V, &mut olo_interface::Cx<V>) -> Vec<Menu> + 'static) {
    let said = menus(view, cx);
    let ask = cx.asks(move |v: &mut V, _: &(), cx: &mut olo_interface::Cx<V>| menus(v, cx));
    offer_asked(cx, said, move |cx| ask(&(), cx));
}

/// [`offer`] for a window whose menus aren't its view's to say: `said`
/// now, and `now` when they're used (None: it can't just then, and they
/// stay as last said), as [`MenuBar::asked`].
pub fn offer_asked(cx: &mut WindowCx, mut said: Vec<Menu>, now: impl Fn(&mut WindowCx) -> Option<Vec<Menu>> + 'static) {
    resolve(&mut said, olo_kit_base::keys::terminal_app());
    replace_offer(cx, Offered(said, Some(Rc::new(now))));
}

fn replace_offer(cx: &mut WindowCx, menus: Offered) {
    if let Some(context) = &mut cx.window_state::<Bar>().context
        && !context.on_bar
    {
        // Keep the known command names to reject a stale invocation.
        context.now = None;
    }
    *cx.window_state::<Offered>() = menus;
}

/// What a window offers without a bar ([`set_menus`]), and how to ask
/// for it again ([`offer`]).
#[derive(Default)]
struct Offered(Vec<Menu>, Option<MenusNow>);

/// Opens bar menu `i` under its title `title` (in the window), by a
/// press on it or sliding onto it; the » title's (`more`, the first menu
/// that didn't fit), the rest of them as its submenus.
fn open_bar_menu(cx: &mut WindowCx, i: usize, title: Bounds<Pixels>, pressed: bool, more: Option<usize>) -> Option<LocalWindow<MenuPopup>> {
    let bar = cx.window_state::<Bar>();
    let menu = match more {
        Some(first) if i == first => bar.menus[first.min(bar.menus.len())..].iter().fold(Menu::new("More Menus"), |m, sub| m.submenu(sub.clone())),
        _ => bar.menus.get(i)?.clone(),
    };
    let on_command = bar.on_command.clone();
    close_bar_menu(cx);
    // Its popup gone (chosen, put away, a click elsewhere): no menu open,
    // unless another has opened since. By its popup, not its place: the
    // menu it replaced goes after the new one opens, and a menu that
    // slid open and then was pressed open again is the same menu.
    let mine: Rc<Cell<Option<WindowId>>> = Rc::default();
    let closing = mine.clone();
    let on_close: OnClose = Rc::new(move |cx: &mut WindowCx| {
        let bar = cx.window_state::<Bar>();
        if bar.open.is_some_and(|(_, h, _)| Some(h.id()) == closing.get()) {
            bar.open = None;
            bar.shared.open.set(None);
            repaint_bar(cx);
        }
    });
    let place = Place { anchor: title, corner: Corner::BottomLeft, ..Place::default() };
    let origin = cx.window_id();
    let handle = open(cx, menu, place, on_command, Parent::Bar, origin, Some(on_close));
    mine.set(handle.map(|h| h.id()));
    let bar = cx.window_state::<Bar>();
    bar.open = handle.map(|h| (i, h, title));
    bar.pressed = pressed;
    bar.shared.open.set(handle.map(|_| i));
    repaint_bar(cx);
    handle
}

fn unique_title(titles: &[(SharedString, f32)], title: &str) -> Option<usize> {
    let mut hits = titles.iter().enumerate().filter_map(|(i, (t, _))| (t.as_ref() == title).then_some(i));
    let first = hits.next()?;
    hits.next().is_none().then_some(first)
}

/// A press or a slide starts on the titles that were drawn. The
/// refresh can move one, remove it or fold it into More Menus.
fn point_at_title(cx: &mut WindowCx, drawn: &[(SharedString, f32)], position: Point<Pixels>, pressed: bool) {
    let bounds = cx.listener_bounds();
    let node = cx.listener_node();
    let bar = cx.window_state::<Bar>();
    bar.node = node;
    if !pressed && bar.open.is_none() {
        return;
    }
    let (rects, more) = title_rects(drawn, bounds);
    let Some(i) = rects.iter().position(|r| r.contains(&position)) else { return };
    // Keep a title closed if this press put it away. A menu opened
    // by sliding onto its title stays open for the first press.
    let skip = (pressed && bar.closed.take() == Some(i)) || bar.open.is_some_and(|(open, ..)| open == i);
    if pressed {
        cx.stop_propagation();
    }
    if skip {
        return;
    }
    menus_now(cx);
    let menus = &cx.window_state::<Bar>().menus;
    if menus.iter().map(|m| &m.title).eq(drawn.iter().map(|(title, _)| title)) {
        // Even duplicate titles have distinct hit areas on an unchanged bar.
        let _ = open_bar_menu(cx, i, rects[i], pressed, more);
        return;
    }
    let current = bar_titles(menus);
    let (rects, folded) = title_rects(&current, bounds);
    let target = if more == Some(i) {
        folded
    } else {
        let title = drawn[i].0.as_ref();
        if unique_title(drawn, title).is_none() {
            return;
        }
        unique_title(&current, title).filter(|&at| at < folded.unwrap_or(rects.len()))
    };
    if let Some(at) = target {
        let _ = open_bar_menu(cx, at, rects[at], pressed, folded);
    }
}

/// Open the first menu on the bar with its first available item lit.
pub fn focus_menu_bar(cx: &mut WindowCx) -> bool {
    open_from_key(cx, BarKey::First)
}

/// Open the menu with this title (as displayed), even inside More Menus.
/// The first available item is lit. Nothing runs until the user chooses.
pub fn open_menu_by_key(cx: &mut WindowCx, title: &str) -> bool {
    open_from_key(cx, BarKey::Title(title))
}

/// Open a submenu by its command, through More Menus if necessary.
pub fn open_submenu(cx: &mut WindowCx, command: &str) -> bool {
    open_from_key(cx, BarKey::Choice(command))
}

enum BarKey<'a> {
    First,
    Step(usize, isize),
    Title(&'a str),
    Choice(&'a str),
}

// A window can put a status and a button beside the bar. Use the same
// title positions and overflow menu for clicks, keys and agent requests.
fn bar_bounds(cx: &mut WindowCx) -> Bounds<Pixels> {
    cx.window_state::<Bar>().shared.bounds.get().unwrap_or_else(|| Bounds { origin: point(px(0.), px(0.)), size: size(cx.viewport_size().width, px(BAR_HEIGHT)) })
}

fn open_from_key(cx: &mut WindowCx, key: BarKey<'_>) -> bool {
    menus_now(cx);
    let menus = &cx.window_state::<Bar>().menus;
    let titles = bar_titles(menus);
    let owner = match key {
        BarKey::Title(title) => unique_title(&titles, title),
        BarKey::Choice(command) => menus.iter().position(|m| m.contains_opener(command)),
        _ => Some(0),
    };
    let Some(owner) = owner else { return false };
    let (rects, more) = title_rects(&titles, bar_bounds(cx));
    if rects.is_empty() {
        return false;
    }
    let i = match key {
        BarKey::Step(..) if rects.len() == 1 => return false,
        BarKey::Step(from, by) => (from as isize + by).rem_euclid(rects.len() as isize) as usize,
        _ => owner.min(more.unwrap_or(owner)),
    };
    let Some(popup) = open_bar_menu(cx, i, rects[i], false, more) else { return false };
    popup
        .update(cx, |menu, cx| match key {
            BarKey::Choice(command) => menu.show_choice(command, cx),
            BarKey::Title(_) if more == Some(i) => {
                let row = owner - i;
                menu.selected = Some(row);
                menu.reveal();
                menu.enter_submenu(row, cx);
            }
            _ => menu.select_first(cx),
        })
        .is_some()
}

/// Opens the window's menu bar's menu titled `title`, as a click on its
/// title does: hung from the title, which is lit while it's open. For an
/// agent or a test that opens a menu by its name (the bar is across the
/// window's top). Whether it did: false where the bar has no such title
/// shown, as for one folded into the » of a bar too narrow for it (open
/// that, "More Menus", to reach it). (One at the »'s place opened More
/// Menus and said it had opened the menu asked for: Astra's and Neon's
/// reviews, 2026-11-29.)
pub fn open_bar_menu_titled(cx: &mut WindowCx, title: &str) -> bool {
    menus_now(cx);
    let titles = bar_titles(&cx.window_state::<Bar>().menus);
    let (rects, more) = title_rects(&titles, bar_bounds(cx));
    let shown = more.unwrap_or(rects.len());
    let Some(i) = unique_title(&titles, title).filter(|&i| i < shown) else { return false };
    open_bar_menu(cx, i, rects[i], false, more).is_some()
}

/// The window's own bar's settings (`app_menu::settings_now`): None for a
/// window with no bar; for one with a bar, the panel its first enabled
/// settings item opens, or none (no settings item, or only a dimmed one:
/// a bar that doesn't offer them isn't a bar that has none, and the app's
/// last one's opened in its place: Astra's and Neon's reviews,
/// 2026-11-29).
pub(crate) fn bar_settings(cx: &mut WindowCx) -> Option<Option<String>> {
    menus_now(cx);
    let menus = &cx.window_state::<Bar>().menus;
    (!menus.is_empty()).then(|| crate::app_menu::first_settings(menus))
}

/// Puts the bar's open menu away.
fn close_bar_menu(cx: &mut WindowCx) {
    let bar = cx.window_state::<Bar>();
    bar.shared.open.set(None);
    if let Some((_, handle, _)) = bar.open.take() {
        handle.update(cx, |m, cx| m.close(cx));
    }
    repaint_bar(cx);
}

impl IntoElement for MenuBar {
    fn into_element(self) -> Element {
        // (Its frame draws it, pinned: `BarPinned`.)
        let made = self.made;
        if self.pinned {
            // (Nothing, holding the window's bar as its view's.)
            return canvas(move |_, _| {
                let _ = &made;
            })
            .w_full()
            .h(px(0.0))
            .flex_shrink_0()
            .into_element();
        }
        let (titles, shared) = (Rc::new(self.titles), self.shared);
        let (down, slide) = (titles.clone(), titles.clone());
        // Kept while the titles and the open one are the same (a key
        // typed in the window draws its line, not the bar too); a menu
        // opening or put away paints it again itself (`repaint_bar`).
        let look = {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for (title, width) in titles.iter() {
                (title, width.to_bits()).hash(&mut hasher);
            }
            shared.open.get().hash(&mut hasher);
            hasher.finish()
        };
        canvas(move |g, b| {
            // (Held while it's shown: the window's bar is its view's.)
            let _ = &made;
            shared.bounds.set(Some(b));
            // Its titles sit where their own widths put them, not on a
            // column of what lies below the bar (as Toolbar and TabStrip
            // mark their own grid); titles inside the bar still share it.
            crate::review::own_grid(g, b);
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.menu_background));
            // BeOS's bevel: light top and left, dark bottom.
            style::hline(g, b.left(), b.right(), b.top(), style::c(p.shine));
            style::vline(g, b.left(), b.top(), b.bottom(), style::c(p.shine));
            style::hline_above(g, b.left(), b.right(), b.bottom(), style::tint(p.menu_background, 1.4));
            let open = shared.open.get();
            let font = style::ui_font(FontWeight::NORMAL);
            let (rects, more) = title_rects(&titles, b);
            for (i, r) in rects.into_iter().enumerate() {
                let ink = if open == Some(i) {
                    // Between the bar's bevel lines, on device pixels.
                    let line = style::hairline(g);
                    style::fill_rect(g, Bounds::from_corners(point(r.left(), b.top() + line), point(r.right(), b.bottom() - line)), style::c(p.menu_selected_background));
                    style::c(p.menu_selected_item_text)
                } else {
                    style::c(p.menu_item_text)
                };
                // (The » of the menus that didn't fit.)
                let title = if more == Some(i) {
                    crate::widgets::toolbar::chevrons(g, r, ink, false);
                    // (Said in the language chosen, as its menu's title is:
                    // English here, a lint in French found no "Autres
                    // menus": Astra's review, 2026-11-29.)
                    SharedString::from(crate::words::tr("More Menus"))
                } else {
                    let title = titles[i].0.clone();
                    style::label(g, r.left() + px(BAR_PAD), r.center().y, style::Align::Left, title.clone(), style::PLAIN_SIZE, font.clone(), ink);
                    title
                };
                g.agent(agent::Node { role: "MenuBarItem", name: Some(title), bounds: r, enabled: true, clickable: true, selected: Some(open == Some(i)), ..Default::default() });
            }
        })
        .paint_key(look)
        // (A window's menus work on what has its keyboard: the bar
        // never takes it.)
        .keeps_focus()
        // Menus open on the press, as on BeOS.
        .on_mouse_down(MouseButton::Left, move |e, cx| point_at_title(cx, &down, e.position, true))
        // Sliding across the bar with one open opens the others.
        .on_mouse_move(move |e, cx| point_at_title(cx, &slide, e.position, false))
        .w_full()
        .h(px(BAR_HEIGHT))
        .flex_shrink_0()
    }
}

#[cfg(all(test, feature = "lint"))]
#[path = "menu_control_tests.rs"]
mod menu_control_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "lint")]
    #[test]
    fn a_terminal_without_a_keyboard_profile_keeps_plain_control_v_in_the_shell() {
        use crate::lint;
        use std::sync::mpsc;

        let mut root = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            let dir = root.insert(crate::test_dir::new("terminal-keys-")).path();
            cmd.env_clear()
                .current_dir(dir)
                .env("HOME", dir)
                .env("XDG_RUNTIME_DIR", dir)
                .env("OLO_SOCKET", dir.join("no-display"))
                .env("OLO_DATA", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
        })
        .is_some()
        {
            return;
        }
        olo_kit_base::keys::set_app_id("olo.terminal");
        let _lint = lint::Lint::new();
        assert!(!olo_kit_base::keys::command_key(), "this test requires a fresh app without a profile");
        struct Terminal(olo_interface::FocusHandle, mpsc::Sender<String>);
        impl View for Terminal {
            type Message = ();
            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let menus = || vec![Menu::new("Edit").item("Paste", "paste").shift_key("v")];
                let bar = MenuBar::asked(cx, menus(), move |_| Some(menus()), on_command, true);
                let input = div().size_full().track_focus(&self.0).on_key_down(cx.listener(|w: &mut Self, event: &KeyDownEvent, cx| {
                    if terminal_shortcut(cx, &event.keystroke).is_none() {
                        w.1.send("shell".into()).unwrap();
                        cx.stop_propagation();
                    }
                }));
                div().size_full().flex().flex_col().child(bar).child(input).into_element()
            }
            fn command(&mut self, action: &str, _: &mut Cx<Self>) -> bool {
                self.1.send(action.into()).unwrap();
                true
            }
        }
        let (sent, seen) = mpsc::channel();
        let window = crate::open_window(crate::WindowOptions::new("Keys", 320., 180.), move |cx| {
            let focus = olo_interface::FocusHandle::new();
            focus.focus(cx);
            Terminal(focus, sent)
        });
        for (stroke, expected) in [("ctrl-v", "shell"), ("ctrl-shift-v", "paste")] {
            let pressed = key(stroke);
            let limit = Duration::from_secs(5);
            lint::drawn(&window, move |cx| cx.headless_key_event(pressed)).recv_timeout(limit).unwrap();
            assert_eq!(seen.recv_timeout(limit).unwrap(), expected, "{stroke}");
            lint::settle(&window);
            assert!(seen.try_recv().is_err(), "{stroke} arrived twice");
        }
    }

    #[test]
    fn disabled_submenu_withholds_its_commands_and_settings() {
        use crate::app_menu::{first_settings, settings_command};

        let shortcut = key("ctrl-k").keystroke;
        let child = Menu::new("Account").submenu(Menu::new("Manage").open_with("Manage", "manage").item("Account Settings", settings_command("account")).item("Edit", "edit-account").key("k"));
        let menu = Menu::new("File").submenu(child);
        assert!(menu.any_enabled());
        assert_eq!(menu.find_shortcut(&shortcut), Some("edit-account"));
        assert!(menu.contains_opener("manage"));
        assert_eq!(first_settings(std::slice::from_ref(&menu)).as_deref(), Some("account"));

        let disabled = menu.enabled(false);
        assert!(!disabled.any_enabled());
        assert_eq!(disabled.find_shortcut(&shortcut), None);
        assert!(!disabled.contains_opener("manage"));
        assert_eq!(disabled.command_enabled("edit-account", true), Some(false));
        assert_eq!(
            disabled.entries("test").entries.into_iter().map(|row| (row.command, row.enabled)).collect::<Vec<_>>(),
            [("manage".to_owned(), false), (settings_command("account"), false), ("edit-account".to_owned(), false)]
        );

        let fallback = Menu::new("Edit").item("Display Settings", settings_command("display"));
        assert_eq!(first_settings(&[disabled.clone(), fallback]).as_deref(), Some("display"));
        let MenuItem::Submenu(root) = &disabled.items[0] else { unreachable!() };
        assert_eq!(first_settings(std::slice::from_ref(root)), None);
    }

    #[test]
    fn a_late_menu_choice_keeps_the_keyboard_selection_and_waits_for_a_fresh_click() {
        let _lint = crate::lint::Lint::new();
        let window = fields();
        let (sent, received) = std::sync::mpsc::channel();
        let open = || {
            let sent = sent.clone();
            asked(&window, move |cx| {
                let menu = Menu::new("").item("First", "first").item("Targets", "loading").detail("Loading…").enabled(false).item("Last", "last");
                context_menu(cx, menu, Point::default(), move |command, _| sent.send(command.to_owned()).unwrap()).unwrap();
            });
            let at = in_menu(&window, |menu, cx| menu.row(1, cx.viewport_size().width).center()).unwrap();
            in_menu(&window, move |_, cx| cx.headless_move(at, None, Default::default())).unwrap().recv_timeout(HANG_GUARD).unwrap();
            at
        };
        let at = open();
        in_menu(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).unwrap().recv_timeout(HANG_GUARD).unwrap();
        in_menu(&window, |menu, cx| {
            let item = Menu::new("").item("Targets", "one").items.pop().unwrap();
            assert!(menu.complete_item("loading", item.clone(), cx));
            assert!(!menu.complete_item("loading", item, cx));
        })
        .unwrap();
        in_menu(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).unwrap().recv_timeout(HANG_GUARD).unwrap();
        let rows = menu_nodes(&window).expect("releasing over the new choice must keep the popup open");
        assert!(rows.iter().any(|row| row.name.as_deref() == Some("Targets") && row.selected == Some(true) && row.enabled));
        assert!(received.try_recv().is_err());
        for down in [true, false] {
            in_menu(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).unwrap().recv_timeout(HANG_GUARD).unwrap();
        }
        assert_eq!(received.recv_timeout(HANG_GUARD).unwrap(), "one");
        assert!(gone(&window));

        open();
        press(&window, &["down", "down"]);
        in_menu(&window, |menu, cx| {
            let choices = Menu::new("Targets").item("One", "one").item("Two", "two");
            assert!(menu.complete_item("loading", MenuItem::Submenu(choices), cx));
        })
        .unwrap();
        assert!(menu_nodes(&window).unwrap().iter().any(|row| row.name.as_deref() == Some("Last") && row.selected == Some(true)));
        press(&window, &["up", "right"]);
        assert_eq!(asked(&window, |cx| open_menus(cx).len()), 2);
        // A context submenu opens without a selected row.
        for key in ["down", "enter"] {
            in_menu(&window, move |menu, cx| menu.sub.unwrap().1.with(cx, |cx| cx.headless_key(key)).unwrap()).unwrap().recv_timeout(HANG_GUARD).unwrap();
        }
        asked(&window, |_| ());
        assert_eq!(received.try_recv().unwrap(), "one");
        window.close();
    }

    #[test]
    fn a_popup_skips_disabled_submenus_and_reports_a_disabled_root() {
        let _lint = crate::lint::Lint::new();
        let window = fields();
        let (sent, received) = std::sync::mpsc::channel();
        asked(&window, move |cx| {
            let hidden = Menu::new("Unavailable").item("Hidden Action", "hidden").detail("Choose a document first").keys("Ctrl+K");
            let menu = Menu::new("Actions").submenu(hidden).enabled(false).item("Continue", "continue");
            context_menu(cx, menu, point(px(40.0), px(60.0)), |_, _| {}).unwrap();
        });
        let rows = menu_nodes(&window).expect("the menu is open");
        let unavailable = rows.iter().find(|node| node.name.as_deref() == Some(crate::words::tr("Unavailable"))).unwrap();
        assert!(!unavailable.enabled && !unavailable.clickable);
        assert_eq!(
            in_menu(&window, |popup, cx| {
                popup.select_first(cx);
                popup.open_sub(0, cx);
                (popup.selected, popup.sub.is_none())
            }),
            Some((Some(1), true))
        );
        asked(&window, move |cx| {
            put_away(cx);
            let menu = Menu::new("Actions").submenu(Menu::new("Unavailable").item("Hidden Action", "hidden").detail("Choose a document first").keys("Ctrl+K")).enabled(false);
            let MenuItem::Submenu(root) = menu.items.into_iter().next().unwrap() else { unreachable!() };
            context_menu(cx, root, point(px(40.0), px(60.0)), move |command, _| sent.send(command.to_owned()).unwrap()).unwrap();
        });
        let rows = menu_nodes(&window).expect("the root menu is open");
        let hidden = rows.iter().find(|node| node.name.as_deref() == Some("Hidden Action")).unwrap();
        assert_eq!((hidden.enabled, hidden.clickable, hidden.value.as_deref()), (false, false, Some("Choose a document first")));
        assert!(!asked(&window, |cx| choose_shown(cx, "hidden")));
        assert!(received.try_recv().is_err());
        asked(&window, put_away);
        window.close();
    }

    #[test]
    fn a_menu_refuses_known_commands_when_disabled_or_unavailable() {
        use olo_kit_base::commands::InvocationResult::{Disabled, MenusUnavailable};

        let _lint = crate::lint::Lint::new();
        let window = fields();
        asked(&window, |cx| {
            let menus = || {
                vec![
                    Menu::new("File").item("Save", "save").enabled(false).submenu(Menu::new("Export").item("Picture", "picture")).enabled(false),
                    Menu::new("Edit").item("Copy", "copy").enabled(false).item("Copy Selection", "copy"),
                ]
            };
            offer_asked(cx, menus(), move |_| Some(menus()));
            assert_eq!(invocation_refusal(cx, "save"), Some(Disabled));
            assert_eq!(invocation_refusal(cx, "picture"), Some(Disabled));
            assert_eq!(invocation_refusal(cx, "copy"), None);
            offer_asked(cx, menus(), |_| None);
            assert_eq!(invocation_refusal(cx, "copy"), Some(MenusUnavailable));
            assert_eq!(invocation_refusal(cx, "unlisted"), None);
        });
        window.close();
    }

    #[test]
    fn context_commands_follow_the_window_without_adding_bar_titles() {
        use olo_kit_base::commands::InvocationResult::{self, Disabled, Handled, MenusUnavailable};

        struct Document {
            enabled: bool,
            selection: bool,
            calls: usize,
        }

        impl View for Document {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let bar = MenuBar::of(self, cx, |_, _| vec![Menu::new("File").item("Save", "save")]);
                offer(self, cx, |_, _| vec![Menu::new("Fallback").item("Paste", "paste")]);
                offer_context(self, cx, |v, _| {
                    if !v.selection {
                        return Vec::new();
                    }
                    let selection = Menu::new("Selection").item("Inspect Selection", "inspect-selection").key("k");
                    vec![Menu::new("Document Tools").submenu(selection).enabled(v.enabled)]
                });
                bar.into_element()
            }

            fn command(&mut self, command: &str, _: &mut Cx<Self>) -> bool {
                assert_eq!(command, "inspect-selection");
                self.calls += 1;
                true
            }
        }

        fn invoke(cx: &mut WindowCx) -> InvocationResult {
            invocation_refusal(cx, "inspect-selection").unwrap_or_else(|| Handled(cx.command("inspect-selection")))
        }

        let _lint = crate::lint::Lint::new();
        let open = |title: &'static str, enabled| crate::open_window(crate::WindowOptions::new(title, 420., 220.), move |_| Document { enabled, selection: true, calls: 0 });
        let first = open("First", true);
        let second = open("Second", false);
        crate::lint::drawn(&second, |cx| cx.headless_active(true));
        let titles = crate::lint::drawn(&first, |cx| agent::tree(cx).nodes.into_iter().filter(|n| n.role == "MenuBarItem").filter_map(|n| n.name).collect::<Vec<_>>());
        assert_eq!(titles, [crate::words::tr("File")]);
        asked(&first, |cx| {
            assert!(!open_bar_menu_titled(cx, "Document Tools"));
            assert!(shortcut_command(cx, &key("ctrl-k").keystroke).is_none());
            let entries = window_menus(cx).iter().flat_map(|m| m.entries("test").entries).collect::<Vec<_>>();
            assert_eq!(entries.iter().map(|e| e.command.as_str()).collect::<Vec<_>>(), ["save", "inspect-selection"]);
            assert!(entries[1].enabled);
            assert_eq!(entries[1].path, [crate::words::tr("Document Tools"), crate::words::tr("Selection")]);
        });
        assert_eq!(asked(&first, invoke), Handled(true));
        assert_eq!(asked(&second, invoke), Disabled);
        assert_eq!(seen(&second, |doc| doc.calls), 0);

        // The view changes without drawing again. A choice from the
        // previous list must respect both dimmed and removed items.
        seen(&first, |doc| doc.enabled = false);
        assert_eq!(asked(&first, invoke), Disabled);
        assert!(!asked(&first, |cx| window_menus(cx)[1].entries("test").entries[0].enabled));
        seen(&first, |doc| doc.selection = false);
        assert_eq!(asked(&first, |cx| window_menus(cx).len()), 1);
        assert_eq!(asked(&first, invoke), Disabled);
        asked(&first, |cx| {
            assert_eq!(cx.update_main_view(|_: &mut Document, cx| invoke(cx)), Some(MenusUnavailable));
            assert_eq!(invocation_refusal(cx, "unlisted"), None);
        });
        assert_eq!(seen(&first, |doc| doc.calls), 1);
        first.close();
        second.close();
    }

    #[test]
    fn a_barless_window_publishes_its_own_change_menu_and_withdraws_stale_commands() {
        use olo_kit_base::commands::InvocationResult::{Disabled, MenusUnavailable};
        struct Keypad(bool);
        impl View for Keypad {
            type Message = ();
            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                offer(self, cx, |_, _| vec![Menu::new("DeskCalc").item("Degrees", "degrees")]);
                offer_context(self, cx, |v, _| if v.0 { vec![Menu::new("Source").item("Ask for a Change…", "otalk-ask")] } else { Vec::new() });
                div()
            }
        }
        let _lint = crate::lint::Lint::new();
        let win = crate::open_window(crate::WindowOptions::new("DeskCalc", 320., 220.), |_| Keypad(true));
        crate::lint::drawn(&win, |_| {});
        asked(&win, |cx| {
            assert!(bar_menus(cx).is_empty());
            let entries = window_menus(cx).iter().flat_map(|m| m.entries("test").entries).collect::<Vec<_>>();
            assert_eq!(entries.iter().map(|e| e.command.as_str()).collect::<Vec<_>>(), ["degrees", "otalk-ask"]);
            assert_eq!(invocation_refusal(cx, "otalk-ask"), None);
        });
        seen(&win, |v| v.0 = false);
        asked(&win, |cx| {
            assert_eq!(window_menus(cx).len(), 1);
            assert_eq!(invocation_refusal(cx, "otalk-ask"), Some(Disabled));
            set_menus(cx, vec![]);
            assert_eq!(invocation_refusal(cx, "otalk-ask"), Some(MenusUnavailable));
        });
        win.close();
    }

    #[test]
    fn deep_tree_rows_keep_the_sixth_indent_and_five_visible_guides() {
        let row = || Menu::new("Agents").item("Check the release on both displays", "check");
        for scale in [1.0, 1.5, 2.0] {
            let width = popup_size(&row(), scale, 0.0).0;
            for depth in [6, 12] {
                let menu = row().tree(depth, true, vec![true, false, true, false, true, true, true]);
                assert_eq!(popup_size(&menu, scale, 0.0).0, width + 84.0);
                let branch = menu.find_action("check").unwrap().tree.as_ref().unwrap();
                assert_eq!(branch.indent(), 84.0);
                assert_eq!(branch.guide_offsets().collect::<Vec<_>>(), [4.0, 32.0, 60.0]);
            }
        }
    }

    /// A long label with nothing beside it doesn't widen a menu of
    /// detail columns past what its rows need; among keys, and in a
    /// plain menu, the widest label sets the width as it always did.
    #[test]
    fn a_label_alone_runs_under_the_detail_columns() {
        // (Names 100 wide with details 120 wide, and a 190 command below.)
        assert_eq!(labels_width(100.0, 190.0, None, 120.0), 100.0 + DETAIL_LABEL_GAP + 120.0);
        // (A command wider than any row: the menu is as wide as it.)
        assert_eq!(labels_width(100.0, 300.0, None, 120.0), 300.0);
        // (Keys: every label clear of their column.)
        assert_eq!(labels_width(100.0, 190.0, Some(40.0), 0.0), 190.0 + SHORTCUT_GAP + 40.0);
        assert_eq!(labels_width(100.0, 190.0, Some(40.0), 120.0), 190.0 + SHORTCUT_GAP + 120.0);
        // (Neither: the widest label.)
        assert_eq!(labels_width(0.0, 190.0, None, 0.0), 190.0);
    }

    /// A menu's height from its counts is the height its rows make, laid
    /// one by one, at every scale.
    #[test]
    fn a_menus_height_from_its_counts_is_its_rows() {
        let menu = Menu::new("File").item("New", "new").item("Open", "open").separator().item("Close", "close").separator().separator().item("Quit", "quit");
        assert_eq!(counts(&menu), (4, 3));
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let pitch = Pitch::at(scale);
            assert_eq!(content_of(counts(&menu), &pitch), pitch.offset(&menu, menu.items.len()), "at {scale}×");
        }
    }

    /// On the line between two rows the pointer is on the lower, for a
    /// click and for the wheel's lit row alike; over a dimmed upper row
    /// at its last pixel, still the dimmed one (lighting nothing), never
    /// the action under it (Astra's review, 2026-11-29).
    #[test]
    fn a_row_boundary_is_the_lower_rows_for_clicks_and_the_wheel() {
        let row = |i: usize, top: f32| (i, Bounds::from_corners(point(px(1.0), px(top)), point(px(199.0), px(top + 20.0))));
        let rows = || [row(0, 4.0), row(1, 24.0), row(2, 44.0)].into_iter();
        assert_eq!(row_hit(rows(), point(px(50.0), px(24.0))), Some(1), "on the line: the lower");
        assert_eq!(row_hit(rows(), point(px(50.0), px(23.9))), Some(0));
        assert_eq!(row_hit(rows(), point(px(50.0), px(64.0))), None, "past the last: none");
        assert_eq!(row_hit(rows(), point(px(199.0), px(30.0))), None, "on the right edge: off the rows");
        // (Row 0 dimmed: on its last pixel the wheel lights nothing, the
        // row lit before staying as it was off the rows; a click finds the
        // same row, which takes nothing.)
        let under = row_hit(rows(), point(px(50.0), px(23.5)));
        assert_eq!(under, Some(0));
        assert_eq!(lit_after(Some(2), under, false), None, "a dimmed row lights nothing");
    }

    /// The pointer on a row lights it if it can be chosen, and lights
    /// none if it can't (a dimmed row, a note, a separator); off the
    /// rows, what was lit stays lit.
    #[test]
    fn a_row_that_cant_be_chosen_lights_nothing() {
        assert_eq!(lit_after(Some(1), Some(2), true), Some(2), "another row");
        assert_eq!(lit_after(Some(1), Some(5), false), None, "a dimmed row: none lit, not the row left");
        assert_eq!(lit_after(Some(1), None, false), Some(1), "in the padding");
        assert_eq!(lit_after(None, Some(0), true), Some(0));
    }

    /// A menu hung from a button narrower than a menu is as narrow as the
    /// button (a button's least width at least) where its words allow; a
    /// context menu, or one hung from something wide, is a menu's least
    /// width, as before (Opus's look, 2026-11-28: New ▾'s menu 42 points
    /// wider than New ▾).
    #[test]
    fn a_menu_hung_from_a_button_is_as_narrow_as_the_button() {
        let menu = Menu::new("New").item("Folder", "folder").item("Text File", "text");
        let from = |w: f32| hung_from(Bounds { origin: point(px(0.0), px(0.0)), size: size(px(w), px(24.0)) });
        let wide = |least: Option<f32>| popup_size_hung(&menu, 1.0, least.unwrap_or(MIN_WIDTH), least.is_some()).0;
        // (What its words need, borders and all.)
        let need = popup_size(&menu, 1.0, 0.0).0;
        assert!(need < MIN_WIDTH, "its words narrower than a menu: {need}");
        assert_eq!(from(0.0), None, "a context menu");
        assert_eq!(from(1.0), None, "a point");
        // (Both ways of opening a context menu: a menu's least width.)
        assert_eq!(context_place(point(px(40.0), px(40.0))).least, None);
        // (Its words need a few points more than the 80-point button: as
        // wide as the button, the right margin the less.)
        assert!(need > 80.0 && need - 80.0 <= SNUG, "{need}");
        assert_eq!(wide(from(80.0)), 80.0, "as wide as its 80-point button");
        assert_eq!(wide(from(24.0)), olo_kit_base::metrics::BUTTON_MIN_WIDTH, "from a small icon: a button's least width");
        assert_eq!(wide(from(110.0)), 110.0);
        assert_eq!(wide(from(300.0)), MIN_WIDTH + 2.0 * POPUP_BORDER, "from a wide row: as menus are");
        assert_eq!(wide(from(0.0)), MIN_WIDTH + 2.0 * POPUP_BORDER);
        // (Words wider than the button: as wide as they need.)
        let long = Menu::new("New").item("A Folder of Many Long Words", "folder");
        assert_eq!(popup_size(&long, 1.0, from(80.0).unwrap()).0, popup_size(&long, 1.0, 0.0).0);
    }

    /// A bar's titles where they fit; where they don't, as many as fit
    /// with the » after them, inside the bar, its menu the rest.
    #[test]
    fn titles_that_dont_fit_go_in_the_more_title() {
        let titles: Vec<(SharedString, f32)> = ["File", "Edit", "Font", "Paragraph", "Table", "Document"].iter().map(|t| (SharedString::from(*t), 50.0)).collect();
        let bar = |w: f32| Bounds { origin: point(px(0.0), px(0.0)), size: size(px(w), px(BAR_HEIGHT)) };
        let (rects, more) = title_rects(&titles, bar(400.0));
        assert_eq!((rects.len(), more), (6, None));
        let (rects, more) = title_rects(&titles, bar(250.0));
        let first = more.expect("they don't all fit");
        assert_eq!(rects.len(), first + 1);
        assert!(first >= 3 && first < 6, "{first}");
        assert!(rects.last().is_some_and(|r| r.right() <= px(250.0) && (f32::from(r.size.width) - MORE_TITLE).abs() < 1e-3), "{rects:?}");
        // None fits: the » alone.
        let (rects, more) = title_rects(&titles, bar(40.0));
        assert_eq!((rects.len(), more), (1, Some(0)));
    }

    #[test]
    fn a_window_emoji_takes_room_only_when_the_window_menu_can_draw_it() {
        let menu = Menu::new("Windows").item("Garden notes for next spring", "go");
        let width = |menu: &Menu| popup_size(menu, 1.5, 0.0).0;
        let plain = width(&menu);
        let absent = SharedString::from("\u{10ffff}");
        crate::window_emoji::wait_for_mark(&absent, 1.5);
        assert_eq!(width(&menu.clone().window_emoji(absent)), plain);
        if crate::window_emoji::kit_shapes()("🌱") == Some(true) {
            let seedling = SharedString::from("🌱");
            crate::window_emoji::wait_for_mark(&seedling, 1.5);
            assert_eq!(width(&menu.window_emoji(seedling)), plain + crate::window_emoji::ADVANCE);
        }
    }

    /// Every tabbed app's Move to Window ▸: the other windows by title in
    /// natural order, each its command; none, a greyed line.
    #[test]
    fn move_to_window_lists_the_others() {
        crate::test_language::in_language("en", || {
            let m = Menu::move_to_window("Move to Window", [("Notes 10".to_owned(), "to:10".to_owned()), ("notes 2".to_owned(), "to:2".to_owned()), ("Build".to_owned(), "to:b".to_owned())]);
            assert_eq!(m.title, "Move to Window");
            let items: Vec<(String, String, bool)> = m
                .items
                .iter()
                .filter_map(|i| match i {
                    MenuItem::Action(a) => Some((a.label.to_string(), a.command.to_string(), a.enabled)),
                    _ => None,
                })
                .collect();
            assert_eq!(items, [("Build".into(), "to:b".into(), true), ("notes 2".into(), "to:2".into(), true), ("Notes 10".into(), "to:10".into(), true)]);
            let none = Menu::move_to_window("Move Group to Window", std::iter::empty());
            assert!(matches!(&none.items[..], [MenuItem::Action(a)] if a.label.to_string() == "No Other Windows" && !a.enabled));
        });
    }

    /// Show on TV ▸: each receiver paired with or added, its command the
    /// receiver's key (its id, or its name without one), then the way to
    /// add another; none, a greyed line above it. A television there as
    /// an AirPlay receiver and as a Chromecast says which each is.
    #[test]
    fn airplay_lists_the_receivers_paired_with() {
        crate::test_language::in_language("en", || {
            use olo_protocol::airplay::{Paired, Speaks, menu_command};
            let said = |m: &Menu| -> Vec<(String, String, bool)> {
                m.items
                    .iter()
                    .filter_map(|i| match i {
                        MenuItem::Action(a) => Some((a.label.to_string(), a.command.to_string(), a.enabled)),
                        _ => None,
                    })
                    .collect()
            };
            let of = |device_id: &str, name: &str, speaks| Paired { device_id: device_id.into(), name: name.into(), speaks };
            let paired = [of("AA:BB:CC:DD:EE:FF", "Front Room", Speaks::AirPlay), of("", "Den", Speaks::AirPlay), of("0123abcd", "Den", Speaks::Cast)];
            let m = Menu::airplay("Show on TV", &paired, "w:");
            assert_eq!(
                said(&m),
                [
                    ("Front Room".into(), "w:airplay-on:AA:BB:CC:DD:EE:FF".into(), true),
                    ("Den (AirPlay)".into(), "w:airplay-on:Den".into(), true),
                    ("Den (Chromecast)".into(), "w:airplay-on:0123abcd".into(), true),
                    ("Add a Receiver…".into(), "w:airplay-settings".into(), true)
                ]
            );
            assert_eq!(menu_command(&said(&m)[0].1["w:".len()..]), Some(Some("AA:BB:CC:DD:EE:FF")));
            let none = said(&Menu::airplay("Play On", &[], ""));
            assert_eq!(none, [("No Receivers Added".into(), "none".into(), false), ("Add a Receiver…".into(), "airplay-settings".into(), true)]);
        });
    }

    #[test]
    fn sorted_by_what_they_say_within_separators_and_down() {
        crate::test_language::in_language("en", || {
            let m = Menu::new("Olo")
                .item("terminal", "t")
                .submenu(Menu::new("Games").item("Zork", "z").item("chess", "c"))
                .item("Item 10", "10")
                .item("Item 2", "2")
                .separator()
                .item("b", "b")
                .item("A", "a")
                .sorted();
            let said: Vec<&str> = m
                .items
                .iter()
                .map(|i| match i {
                    MenuItem::Action(a) => a.label.as_str(),
                    MenuItem::Submenu(s) => s.title.as_str(),
                    MenuItem::Separator => "|",
                })
                .collect();
            assert_eq!(said, ["Games", "Item 2", "Item 10", "terminal", "|", "A", "b"]);
            let MenuItem::Submenu(games) = &m.items[0] else { panic!() };
            assert!(matches!(&games.items[..], [MenuItem::Action(a), MenuItem::Action(b)] if a.label == "chess" && b.label == "Zork"));
        });
    }

    #[test]
    fn the_verb_is_the_menus() {
        crate::test_language::in_language("en", || {
            let menu = Menu::new("Weather").item("Hide", "hide").submenu(
                Menu::new("Move")
                    .item("Workspace 2", "ws:1")
                    .item("Move to Workspace 3", "ws:2")
                    .submenu(Menu::new("Move to Agent Screen").item("agent", "screen:agent"))
                    .submenu(Menu::new("Another Window").item("Kache", "to:1")),
            );
            assert_eq!(review_groups(&menu), ["Move ▸ Move to Workspace 3: the verb is the menu’s, say “Workspace 3”", "Move ▸ Move to Agent Screen: the verb is the menu’s, say “Agent Screen”"]);
            // The verb itself, and the verb and how, are as they should be;
            // a bar's menu (or a popup itself) isn't a group named for a verb.
            let zoom = Menu::new("Weather").submenu(Menu::new("Zoom").item("Zoom", "zoom").item("Zoom Vertically", "zoom-v").item("Back to Its Own Size", "restore"));
            assert!(review_groups(&zoom).is_empty());
            assert!(review_groups(&Menu::new("Go").item("Go to Line…", "go-to-line")).is_empty());
        });
    }

    #[test]
    fn separators_tidied() {
        let menu = Menu::new("M").separator().item("A", "a").separator().separator().item("B", "b").separator().tidied();
        let separators: Vec<bool> = menu.items.iter().map(|item| matches!(item, MenuItem::Separator)).collect();
        assert_eq!(separators, [false, true, false]);
    }

    #[test]
    fn bar_keys_walk_folded_titles_and_choose_only_on_return() {
        struct BarKeys(std::sync::mpsc::Sender<String>, bool);
        impl View for BarKeys {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let mut menus = vec![
                    Menu::new("File").item("Save", "save").enabled(false).item("Close", "close").item("Quit", "quit"),
                    Menu::new("Document and Window Settings for This Project").item("Settings…", "settings"),
                    Menu::new("View").item("Show Sidebar", "sidebar"),
                ];
                if self.1 {
                    menus.truncate(1);
                }
                let send = self.0.clone();
                MenuBar::with(cx, menus, move |id, _| send.send(id.to_owned()).unwrap(), false).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let (send, received) = std::sync::mpsc::channel();
        let window = crate::open_window(crate::WindowOptions::new("Bar", 230.0, 200.0), move |_| BarKeys(send, false));
        crate::lint::drawn(&window, |_| ());

        let choose = |keys: &[&'static str], expected| {
            for &name in keys {
                bar_key(&window, name);
            }
            assert_eq!(received.recv_timeout(HANG_GUARD).unwrap(), expected);
        };
        // File, More Menus, Settings. Back out and open it again.
        assert!(asked(&window, focus_menu_bar));
        choose(&["right", "right", "left", "right", "enter"], "settings");
        // Left wraps to More Menus. Right from its last popup wraps to File.
        assert!(asked(&window, focus_menu_bar));
        choose(&["left", "right", "right", "enter"], "close");
        assert!(asked(&window, |cx| open_menu_by_key(cx, crate::words::tr("View"))));
        assert!(received.try_recv().is_err());
        choose(&["enter"], "sidebar");

        // A single title has no neighbour. Keep the highlighted row.
        window.update(|bar, cx| {
            bar.1 = true;
            cx.invalidate();
        });
        crate::lint::drawn(&window, |_| ());
        for arrow in ["right", "left"] {
            assert!(asked(&window, focus_menu_bar));
            choose(&["down", arrow, "enter"], "quit");
        }
        window.close();
    }

    #[test]
    fn a_window_is_active_for_what_is_chosen_in_its_menu() {
        struct Front(std::sync::mpsc::Sender<bool>);
        impl View for Front {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let send = self.0.clone();
                MenuBar::with(cx, vec![Menu::new("Request").item("Stop…", "stop")], move |_, cx| send.send(cx.is_window_active()).unwrap(), false).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let (send, received) = std::sync::mpsc::channel();
        let window = crate::open_window(crate::WindowOptions::new("Front", 320.0, 200.0), move |_| Front(send));
        crate::lint::drawn(&window, |cx| cx.headless_active(true));
        assert!(asked(&window, focus_menu_bar));
        // The display gives the keyboard to the menu.
        asked(&window, |cx| cx.headless_active(false));
        bar_key(&window, "enter");
        assert!(received.recv_timeout(HANG_GUARD).unwrap());
        crate::lint::until_drawn(&window, "the menu to go", |_, cx| !cx.is_window_active());
        window.close();
    }

    #[test]
    fn a_submenu_shortcut_waits_for_return_on_the_checked_choice() {
        struct Looks(std::sync::mpsc::Sender<String>);
        impl View for Looks {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let choices = Menu::new("Look").open_with("Look…", "looks").item("Light", "light").item("Dark", "dark").checked(true).item("Night", "night");
                let send = self.0.clone();
                MenuBar::with(cx, vec![Menu::new("View").submenu(choices)], move |id, _| send.send(id.to_owned()).unwrap(), false).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let (send, received) = std::sync::mpsc::channel();
        let window = crate::open_window(crate::WindowOptions::new("Looks", 320.0, 200.0), move |_| Looks(send));
        let (ready, drawn) = std::sync::mpsc::channel();
        window.with(move |cx| cx.after_flush(move |_| ready.send(()).unwrap()));
        drawn.recv_timeout(HANG_GUARD).unwrap();
        assert!(asked(&window, |cx| open_submenu(cx, "looks")));
        assert!(received.try_recv().is_err());
        bar_key(&window, "enter");
        assert_eq!(received.recv_timeout(HANG_GUARD).unwrap(), "dark");
        window.close();
    }

    /// Fields as a window's head row has them: one asked to open below,
    /// with headings, what it says and a command; the same left as a
    /// form's; and two of several, the second too narrow for its names.
    struct Fields {
        leads: Vec<bool>,
        turned: Vec<usize>,
        sets: Vec<Vec<bool>>,
        chose: Vec<String>,
        /// What a command opens the field "below" with, and whether the
        /// window is built without that field.
        opener: crate::widgets::menu_field::Opener,
        hid: bool,
        /// The field "below" is disabled.
        off: bool,
    }

    enum FieldsMessage {
        Turned(usize),
        Set(Vec<bool>),
        Chose(String),
    }

    impl View for Fields {
        type Message = FieldsMessage;

        fn message(&mut self, message: FieldsMessage, cx: &mut Cx<Self>) {
            match message {
                FieldsMessage::Turned(i) => self.turned.push(i),
                FieldsMessage::Set(on) => {
                    self.leads = on.clone();
                    self.sets.push(on);
                }
                FieldsMessage::Chose(what) => self.chose.push(what),
            }
            cx.invalidate();
        }

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            use crate::widgets::MenuField;
            let places = || ["Helm", "olo", "jato", "notes"].map(SharedString::from).to_vec();
            let under = |field: MenuField| field.headings([(1, SharedString::from("alpha")), (3, SharedString::from("beta"))]).width(220.0);
            let several = |id: &'static str, wide: f32| {
                MenuField::many(id, ["olo-lead", "jato-lead", "notes-lead"].map(SharedString::from).to_vec(), self.leads.clone(), "No Leads")
                    .all("All Leads")
                    .name(id)
                    .width(wide)
                    .on_change(cx.msg_with(|i: &usize| FieldsMessage::Turned(*i)))
                    .on_chosen(cx.msg_with(|on: &[bool]| FieldsMessage::Set(on.to_vec())))
            };
            let chose = |what: &'static str| cx.msg_with(move |i: &usize| FieldsMessage::Chose(format!("{what} {i}")));
            let below = under(MenuField::new("below", places(), 1))
                .name("below")
                .said("olo on alpha")
                .opens_below()
                .opener(&self.opener)
                .enabled(!self.off)
                .on_change(chose("below"))
                .actions(Menu::new("").item("New Project…", "new"), cx.msg_with(|command: &str| FieldsMessage::Chose(command.to_owned())));
            let over = under(MenuField::new("over", places(), 1)).name("over").on_change(chose("over"));
            div().size_full().flex().flex_col().gap(px(8.0)).p(px(12.0)).children((!self.hid).then_some(below)).child(over).child(several("wide", 320.0)).child(several("narrow", 104.0)).into_element()
        }
    }

    const HANG_GUARD: Duration = crate::lint::DRAWN_GUARD;

    /// (At 1×, as a window with no display opens.)
    fn fields() -> olo_interface::WindowHandle<Fields> {
        crate::open_window(crate::WindowOptions::new("Fields", 420.0, 180.0), |_| Fields {
            leads: vec![true, false, true],
            turned: Vec::new(),
            sets: Vec::new(),
            chose: Vec::new(),
            opener: Default::default(),
            hid: false,
            off: false,
        })
    }

    /// `f` run on the window's looper, once what was sent it before has
    /// been taken.
    fn asked<V: View, R: Send + 'static>(window: &olo_interface::WindowHandle<V>, f: impl FnOnce(&mut WindowCx) -> R + Send + 'static) -> R {
        crate::lint::on(window, f).expect("the window answers")
    }

    #[test]
    fn escape_from_the_bar_returns_typing_only_to_the_original_text_field() {
        struct Form([olo_interface::Child<crate::widgets::TextField>; 2]);

        impl View for Form {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let bar = MenuBar::fixed(cx, vec![Menu::new("Edit").item("Copy", "copy")]);
                div().size_full().flex().flex_col().child(bar).child(&self.0[0]).child(&self.0[1]).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let form = crate::open_window(crate::WindowOptions::new("Form", 320., 180.), |cx| {
            let fields = ["First", "Second"].map(|name| crate::widgets::text_field(cx, |f| f.name(name)));
            fields[0].focus(cx);
            Form(fields)
        });
        for change in ["none", "field", "menu", "workspace"] {
            crate::lint::drawn(&form, move |cx| {
                assert!(focus_menu_bar(cx));
                let menu = cx.window_state::<Bar>().open.unwrap().1;
                menu.with(cx, |panel| panel.headless_key("escape")).unwrap().recv_timeout(HANG_GUARD).unwrap();
                // Another request can arrive between Escape and a letter
                // already sent to the old popup.
                let owner = LocalWindow::<Form>::of(cx).handle(cx);
                match change {
                    "field" => owner.update(|form, cx| form.0[1].focus(cx)),
                    "menu" => owner.with(|cx| {
                        assert!(focus_menu_bar(cx));
                    }),
                    "workspace" => cx.headless_suspended(true),
                    _ => {}
                }
                menu.with(cx, |panel| {
                    for key in ["r->r", "ctrl-a", "backspace"] {
                        panel.headless_key(key).recv_timeout(HANG_GUARD).unwrap();
                    }
                })
                .unwrap();
            });
            let fields = crate::lint::drawn(&form, |cx| cx.update_main_view(|form: &mut Form, cx| form.0.each_ref().map(|f| f.read(cx).text().to_owned())).unwrap());
            assert_eq!(fields, ["r", ""], "{change}");
            asked(&form, put_away);
        }
        form.close();
    }

    #[test]
    fn queued_escapes_close_one_menu_each_and_stop_before_the_document() {
        struct Document(olo_interface::FocusHandle, std::sync::mpsc::Sender<String>);
        impl View for Document {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                div().size_full().track_focus(&self.0).on_key_down(cx.listener(|doc: &mut Self, e: &KeyDownEvent, _| {
                    doc.1.send(e.keystroke.key.clone()).unwrap();
                }))
            }
        }

        let _lint = crate::lint::Lint::new();
        let (send, heard) = std::sync::mpsc::channel();
        let document = send.clone();
        let window = crate::open_window(crate::WindowOptions::new("Document", 320., 180.), move |cx| {
            let focus = olo_interface::FocusHandle::new();
            focus.focus(cx);
            Document(focus, document)
        });
        crate::lint::drawn(&window, |_| ());
        let open = || {
            let choose = send.clone();
            asked(&window, move |cx| {
                let menu = Menu::new("View").submenu(Menu::new("Look").item("Light", "light"));
                context_menu(cx, menu, Point::default(), move |id, _| choose.send(id.to_owned()).unwrap()).unwrap();
            });
            press(&window, &["down", "right"]);
            assert_eq!(asked(&window, |cx| open_menus(cx).len()), 2);
        };
        const CASES: &[(&[&str], usize)] = &[(&["escape"], 1), (&["escape", "escape"], 0), (&["left", "escape"], 0), (&["escape", "escape", "escape"], 0)];
        for &(keys, left) in CASES {
            open();
            // The display can have sent every press and release to the
            // child before the looper takes the first one.
            in_menu(&window, move |menu, cx| {
                menu.sub
                    .unwrap()
                    .1
                    .with(cx, |child| {
                        for name in keys {
                            child.headless_key(name).recv_timeout(HANG_GUARD).unwrap();
                        }
                    })
                    .unwrap();
            })
            .unwrap();
            assert_eq!(asked(&window, |cx| open_menus(cx).len()), left, "{keys:?}");
            assert!(heard.try_recv().is_err(), "the menu chose a command or passed a key to the document");
            asked(&window, put_away);
        }

        // A held key must not dismiss another level. A fresh press
        // already sent to an old child cannot dismiss its replacement.
        for reopen in [false, true] {
            open();
            in_menu(&window, move |menu, cx| {
                let parent = LocalWindow::<MenuPopup>::of(cx).handle(cx);
                menu.sub
                    .unwrap()
                    .1
                    .with(cx, |child| {
                        child.headless_key("escape").recv_timeout(HANG_GUARD).unwrap();
                        if reopen {
                            parent.update(|menu, cx| menu.enter_submenu(0, cx));
                            child.headless_key("escape").recv_timeout(HANG_GUARD).unwrap();
                        } else {
                            let held = KeyDownEvent { is_held: true, ..key("escape") };
                            child.headless_key_event(held).recv_timeout(HANG_GUARD).unwrap();
                            child.headless_key("enter").recv_timeout(HANG_GUARD).unwrap();
                        }
                    })
                    .unwrap();
            })
            .unwrap();
            assert_eq!(asked(&window, |cx| open_menus(cx).len()), if reopen { 2 } else { 1 });
            assert!(heard.try_recv().is_err());
            asked(&window, put_away);
        }
        asked(&window, |cx| cx.headless_key("escape")).recv_timeout(HANG_GUARD).unwrap();
        asked(&window, |_| ());
        assert_eq!(heard.try_recv().unwrap(), "escape");
        window.close();
    }

    #[test]
    fn a_new_menu_takes_keys_queued_before_it_draws() {
        let _lint = crate::lint::Lint::new();
        let window = fields();
        let (send, choices) = std::sync::mpsc::channel();
        asked(&window, move |cx| {
            let menu = Menu::new("").item("First", "first").item("Second", "second");
            let popup = context_menu(cx, menu, Point::default(), move |choice, _| send.send(choice.to_owned()).unwrap()).unwrap();
            popup
                .with(cx, |cx| {
                    for key in ["down", "down", "enter"] {
                        cx.headless_key(key).recv_timeout(HANG_GUARD).unwrap();
                    }
                    // Keep the first draw waiting for the release, even
                    // if the looper would otherwise draw between keys.
                    cx.headless_button(Default::default(), MouseButton::Right, false).recv_timeout(HANG_GUARD).unwrap();
                })
                .unwrap();
            popup.handle(cx).with(|cx| {
                let _ = cx.flush_now();
            });
        });
        let closed = asked(&window, |cx| shown(cx).is_none());
        window.close();
        assert_eq!(choices.try_iter().collect::<Vec<_>>(), ["second"]);
        assert!(closed);
    }

    /// Where the field agents call `name` is, as they read it once the
    /// window has drawn, and what it says.
    fn field<V: View>(window: &olo_interface::WindowHandle<V>, name: &str) -> (Bounds<Pixels>, String) {
        let nodes = crate::lint::drawn(window, |cx| crate::agent::tree(cx).nodes);
        let node = nodes.into_iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no field named {name}"));
        (Bounds { origin: point(px(node.x), px(node.y)), size: size(px(node.width), px(node.height)) }, node.value.unwrap_or_default())
    }

    /// A click in the window at `at`, as a person's: the pointer there,
    /// the button down and up.
    fn click<V: View>(window: &olo_interface::WindowHandle<V>, at: Point<Pixels>) {
        asked(window, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(HANG_GUARD).expect("the display took the move");
        for down in [true, false] {
            asked(window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(HANG_GUARD).expect("the display took the button");
        }
    }

    /// Something done with the menu open over the window, in the menu's
    /// own window with its view in hand. None while no menu is open.
    /// (Never to draw it: a window isn't drawn from inside its own view.
    /// What it drew is [`menu_nodes`]'.)
    fn in_menu<V: View, R: Send + 'static>(window: &olo_interface::WindowHandle<V>, f: impl FnOnce(&mut MenuPopup, &mut Cx<MenuPopup>) -> R + Send + 'static) -> Option<R> {
        asked(window, move |cx| {
            let handle = cx.window_state::<Popped>().menu.as_ref().map(|(handle, _)| *handle)?;
            handle.update(cx, f)
        })
    }

    /// What agents read of the menu open over the window, once the menu
    /// has drawn: read in the menu's own window as its flush ends
    /// (`flush_then`), its view in its place. None while no menu is open.
    fn menu_nodes<V: View>(window: &olo_interface::WindowHandle<V>) -> Option<Vec<olo_kit_base::commands::UiNode>> {
        let (tx, rx) = std::sync::mpsc::channel();
        asked(window, move |cx| {
            let handle = cx.window_state::<Popped>().menu.as_ref().map(|(handle, _)| *handle)?;
            handle.with(cx, |cx| {
                cx.flush_then(move |cx| {
                    let _ = tx.send(crate::agent::tree(cx).nodes);
                });
            })
        })?;
        Some(rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the menu to draw"))
    }

    /// A key as a keyboard sends it: with the character it types, a held
    /// Ctrl, ⌘ or Alt or not.
    fn key(key: &str) -> KeyDownEvent {
        let mut keystroke = olo_interface::Keystroke::parse(key).unwrap_or_else(|_| panic!("{key} is no key"));
        keystroke.key_char = match keystroke.key.as_str() {
            "space" => Some(" ".to_owned()),
            one if one.chars().count() == 1 => Some(one.to_owned()),
            _ => None,
        };
        KeyDownEvent { keystroke, is_held: false }
    }

    /// Send the key to the innermost menu open from the bar.
    fn bar_key<V: View>(window: &olo_interface::WindowHandle<V>, name: &'static str) {
        asked(window, move |cx| {
            let (_, mut popup, _) = cx.window_state::<Bar>().open.unwrap();
            while let Some((_, child)) = popup.update(cx, |menu, _| menu.sub).unwrap() {
                if !child.is_open(cx) {
                    break;
                }
                popup = child;
            }
            popup.with(cx, |cx| cx.headless_key(name)).unwrap()
        })
        .recv_timeout(HANG_GUARD)
        .unwrap();
    }

    /// Send each key through the display to the menu's window.
    fn press<V: View>(window: &olo_interface::WindowHandle<V>, keys: &'static [&'static str]) {
        for name in keys {
            let event = key(name);
            in_menu(window, move |_, cx| cx.headless_key_event(event)).expect("a menu is open").recv_timeout(HANG_GUARD).expect("the display took the key");
        }
    }

    /// A name typed in the open menu after a pause, its letters in one
    /// turn of the menu's looper: they are one name however busy the
    /// machine is, where keys through the display are a name only while
    /// each comes within a moment of the last.
    fn typed<V: View>(window: &olo_interface::WindowHandle<V>, keys: &'static [&'static str]) {
        in_menu(window, move |menu, cx| {
            menu.typing = TypeSelect::default();
            for name in keys {
                menu.key_down(&key(name), cx);
            }
        })
        .expect("a menu is open");
    }

    /// Something read from the window's own view.
    fn seen<V: View, R: Send + 'static>(window: &olo_interface::WindowHandle<V>, f: impl FnOnce(&mut V) -> R + Send + 'static) -> R {
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |view, _| {
            let _ = tx.send(f(view));
        });
        rx.recv_timeout(HANG_GUARD).expect("the window answers")
    }

    /// Whether the menu over the window has gone: asked until it has,
    /// since a menu closes a turn of its looper after it's told to.
    fn gone<V: View>(window: &olo_interface::WindowHandle<V>) -> bool {
        let began = Instant::now();
        while began.elapsed() < HANG_GUARD {
            if asked(window, shown).is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        false
    }

    /// The headings agents read in the menu open over the window, each
    /// with whether it can be chosen, and every role read with them (for
    /// a failure to say).
    fn headings<V: View>(window: &olo_interface::WindowHandle<V>) -> (Vec<(String, bool)>, Vec<String>) {
        let nodes = menu_nodes(window).expect("a menu is open");
        let found = nodes.iter().filter(|n| n.role == "Heading").map(|n| (n.name.clone().unwrap_or_default(), n.enabled)).collect();
        (found, nodes.into_iter().map(|n| n.role).collect())
    }

    /// Whether two boxes are the same, to half a point.
    fn same(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
        let near = |a: Pixels, b: Pixels| (a - b).abs() < px(0.5);
        near(a.left(), b.left()) && near(a.top(), b.top()) && near(a.right(), b.right()) && near(a.bottom(), b.bottom())
    }

    /// The words of the item lit in the open menu.
    fn lit<V: View>(window: &olo_interface::WindowHandle<V>) -> Option<String> {
        in_menu(window, |menu, _| {
            menu.selected.map(|i| match &menu.menu.items[i] {
                MenuItem::Action(a) => a.label.to_string(),
                MenuItem::Submenu(m) => m.title.to_string(),
                MenuItem::Separator => "a line".to_owned(),
            })
        })
        .flatten()
    }

    /// The open menu's items as a person reads them down it: a check
    /// before one that's checked, "#" before a heading, "-" for a line.
    fn read<V: View>(window: &olo_interface::WindowHandle<V>) -> Option<Vec<String>> {
        asked(window, shown).map(|menu| {
            menu.items
                .iter()
                .map(|item| match item {
                    MenuItem::Action(a) if a.heading => format!("# {}", a.label),
                    MenuItem::Action(a) if a.checked => format!("✓ {}", a.label),
                    MenuItem::Action(a) => a.label.to_string(),
                    MenuItem::Submenu(m) => format!("{} ▸", m.title),
                    MenuItem::Separator => "-".to_owned(),
                })
                .collect()
        })
    }

    /// Armada's Colors menu has a separator on its first page only.
    #[test]
    fn a_scrolling_menu_shows_whole_choices_at_both_ends() {
        let _lint = crate::lint::Lint::new();
        let window = fields();
        let colors = asked(&window, |cx| {
            let mut menu = Menu::new("Colors").item("Default", "default").separator();
            for i in 1..=80 {
                menu = menu.item(format!("Color {i}"), format!("color.{i}"));
            }
            popup(cx, menu, Bounds::default(), Corner::BottomLeft, |_, _| ()).expect("the menu opens").handle(cx)
        });
        for arrow in ["Scroll Down", "Scroll Up"] {
            let nodes = menu_nodes(&window).expect("the menu is open");
            let band = nodes.iter().find(|n| n.name.as_deref() == Some(crate::words::tr(arrow))).expect("a scroll arrow");
            for row in nodes.iter().filter(|n| n.role == "MenuItem") {
                assert_eq!(row.height, ITEM_HEIGHT, "{:?} cut beside {arrow}", row.name);
            }
            if arrow == "Scroll Down" {
                let next = nodes.iter().find(|n| n.role == "MenuItem" && n.y >= band.y).unwrap();
                let at = point(px(30.0), px(band.y + 1.0));
                assert!(next.offscreen && next.y == band.y, "the next choice is hidden at the arrow");
                for down in [true, false] {
                    let reply = in_menu(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).unwrap();
                    reply.recv_timeout(HANG_GUARD).expect("the display took the button");
                }
                assert!(menu_nodes(&window).is_some(), "clicking the band chose a hidden item");
                press(&window, &["up"]);
            }
        }
        assert_eq!(lit(&window).as_deref(), Some("Color 80"), "Up reaches the last choice");
        for scale in [1.25, 1.] {
            asked(&colors, move |cx| cx.set_headless_scale(scale));
            crate::lint::until_drawn(&colors, "the scrolling menu scale", move |_, cx| cx.scale_factor() == scale);
            let nodes = menu_nodes(&window).expect("the menu stays open");
            let last = nodes.iter().find(|n| n.name.as_deref() == Some("Color 80")).expect("the last choice");
            assert!(!last.offscreen && last.selected == Some(true), "the selected last row disappeared at {scale}×");
            assert!(!nodes.iter().any(|n| n.name.as_deref() == Some(crate::words::tr("Scroll Down"))), "the menu left the bottom at {scale}×");
            let lines = crate::lint::drawn(&colors, crate::review::drawn_text);
            assert!(lines.iter().any(|line| line.label == "Color 80"), "the last row was cut at {scale}×");
        }
        press(&window, &["escape"]);
        window.close();
    }

    /// A dimmed item says why it is dimmed where its keys go, and an
    /// enabled one shows its keys and not its detail; so does a submenu
    /// whose opener has keys, and one whose items are all dimmed says why
    /// before its triangle. Agents read each reason as its row's value,
    /// and a swatch's name as its row's, in the language the menu is in.
    /// (Agent Armada's Project Folder… drew its keys in place of "update
    /// the host first", so the menu didn't say why it was dimmed; a dimmed
    /// submenu still drew its opener's keys.)
    #[test]
    fn a_dimmed_row_says_why_where_its_keys_go() {
        use crate::words::tr;
        // (The language chosen before any menu is made. The kit chooses it as its first window
        // opens, so a menu made before another test had opened one was in English, and the
        // same menu made after it was in the test's language.)
        crate::words::choose();
        let why = "update the host first";
        let folder = move |menu: Menu| menu.item("Project Folder…", "folder").keys("Cmd+D G").detail(why);
        let (said, keyed) = (Menu::new("Project").item("Project Folder…", "folder").detail(why), Menu::new("Project").item("Project Folder…", "folder").keys("Cmd+D G"));
        // (An opener's keys come from the shortcuts it is known by: given here.)
        let colours = |enabled: bool, keys: Option<&'static str>| {
            let mut colours = Menu::new("Accent Color").open_with("Accent Color…", "accent").item("None", "none").enabled(enabled);
            colours.opener.as_mut().expect("its opener").keys = keys.map(SharedString::from);
            colours
        };
        let project = |colours: Menu, why: Option<&'static str>| {
            let menu = Menu::new("Project").submenu(colours);
            match why {
                Some(why) => menu.detail(why),
                None => menu,
            }
        };
        for scale in [1.0, 1.5, 2.0] {
            assert_eq!(popup_size(&folder(Menu::new("Project")).enabled(false), scale, 0.0), popup_size(&said, scale, 0.0), "dimmed, at {scale}×: room for its reason, none for its keys");
            assert_eq!(popup_size(&folder(Menu::new("Project")), scale, 0.0), popup_size(&keyed, scale, 0.0), "enabled, at {scale}×: room for its keys alone");
            // (Keys wider than the reason, and a reason wider than the keys: each is room for one.)
            assert_eq!(
                popup_size(&project(colours(false, Some("Ctrl+Alt+Shift+F12")), Some("busy")), scale, 0.0),
                popup_size(&project(colours(false, None), Some("busy")), scale, 0.0),
                "a dimmed submenu, at {scale}×: room for its reason, none for its keys"
            );
            assert_eq!(
                popup_size(&project(colours(true, Some("Cmd+D A")), Some(why)), scale, 0.0),
                popup_size(&project(colours(true, Some("Cmd+D A")), None), scale, 0.0),
                "an enabled submenu, at {scale}×: room for its keys alone"
            );
        }
        let _lint = crate::lint::Lint::new();
        let window = fields();
        let teal = crate::style::c(crate::theme::palette().hue(olo_theme::Hue::Teal));
        asked(&window, move |cx| {
            let mut colours = Menu::new("Accent Color").open_with("Accent Color…", "accent").item("None", "none").enabled(false).item("Teal", "teal").swatch(teal).enabled(false);
            colours.opener.as_mut().expect("its opener").keys = Some("Cmd+D A".into());
            let menu = folder(Menu::new("Project"))
                .enabled(false)
                .item("Rename Project…", "rename")
                .keys("Cmd+R")
                .detail("renamed today")
                .submenu(colours)
                .detail(why)
                .item("Cedar Market", "cedar")
                .swatch_named(teal, "Teal")
                .detail("5 of 10 running · 6 need you")
                .item("Studio Headphones", "headphones")
                .detail("80%");
            popup(cx, menu, Bounds::default(), Corner::BottomLeft, |_, _| ()).expect("the menu opens");
        });
        let nodes = menu_nodes(&window).expect("the menu is open");
        let row = |name: &str| nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no row {name}")).clone();
        // (Its rows' words in the menu's language; a detail and a swatch's name as the app gave them.)
        for (name, value, detail, enabled) in [
            ("Project Folder…", Some(why), Some(why), false),
            ("Rename Project…", None, None, true),
            ("Accent Color", Some(why), Some(why), false),
            ("Cedar Market", Some("Teal"), Some("5 of 10 running · 6 need you"), true),
            ("Studio Headphones", Some("80%"), Some("80%"), true),
        ] {
            let row = row(tr(name));
            assert_eq!((row.value.as_deref(), row.enabled), (value, enabled), "{name}");
            let wire = serde_json::to_value(&row).unwrap();
            assert_eq!(wire.get("detail").map(|s| s.as_str().unwrap()), detail, "{name}");
        }
        press(&window, &["escape"]);
        window.close();
    }

    #[test]
    fn the_last_digit_of_each_menu_count_starts_on_the_same_pixel() {
        let _lint = crate::lint::Lint::new();
        let window = fields();
        let (tx, rx) = std::sync::mpsc::channel();
        let menu = asked(&window, move |cx| {
            let choices = Menu::new("").item("Stopped", "stop").detail("2").item("Working", "work").detail("12").item("Host", "host").detail("Offline");
            popup(cx, choices, Bounds::default(), Corner::BottomLeft, move |id, _| tx.send(id.to_owned()).unwrap()).expect("the menu opens").handle(cx)
        });
        // Keep the same popup open as its display changes scale.
        for scale in [1., 1.25, 1., 1.5, 1.75, 2., 1.25] {
            asked(&menu, move |cx| cx.set_headless_scale(scale));
            crate::lint::until_drawn(&menu, "the popup scale", move |_, cx| cx.scale_factor() == scale);
            let (lines, right) = crate::lint::drawn(&menu, |cx| (crate::review::drawn_text(cx), f32::from(cx.viewport_size().width) - POPUP_BORDER - ITEM_RIGHT));
            let label = |text: &str| lines.iter().find(|l| l.label == text).unwrap_or_else(|| panic!("missing {text} at {scale}× in {lines:?}"));
            let (two, twelve, host) = (label("2"), label("12"), label("Offline"));
            assert!(((two.rect.max.x - twelve.rect.max.x) * scale).abs() < 0.01, "the final 2 shifted at {scale}×");
            for line in [two, twelve, host] {
                assert!(line.rect.max.x <= right + 0.01, "{scale}×: {line:?} past {right}");
            }
            assert!((right - host.rect.max.x) * scale < 1., "{scale}×: the text detail moved away from its edge");
        }
        let nodes = menu_nodes(&window).expect("the menu is still open");
        let host = nodes.iter().find(|n| n.detail.as_deref() == Some("Offline") && !n.offscreen).expect("the final item remains visible");
        click(&menu, point(px(host.x + 8.), px(host.y + host.height / 2.)));
        assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), "host");
        window.close();
    }

    #[test]
    fn a_menu_reads_a_program_and_its_status_as_separate_words() {
        let _lint = crate::lint::Lint::new();
        let window = fields();
        asked(&window, |cx| {
            let menu = Menu::new("").item("Build", "build").detail_status("Codex", "Waiting", DetailTone::Warning).item("Review", "review").detail_status("Claude · ", "Done", DetailTone::Muted);
            popup(cx, menu, Bounds::default(), Corner::BottomLeft, |_, _| ()).expect("the menu opens");
        });
        let nodes = menu_nodes(&window).expect("the menu is open");
        let values = nodes.iter().filter(|n| n.role == "MenuItem").filter_map(|n| n.value.as_deref()).collect::<Vec<_>>();
        assert_eq!(values, ["Codex Waiting", "Claude · Done"]);
        press(&window, &["escape"]);
        window.close();
    }

    /// `put_away` takes every menu open over its window, as Escape takes
    /// one, the submenu open from it too, and chooses nothing. A menu open
    /// over another window stays. (Agent Armada's Project menu stayed open
    /// as another project came into the window, and its commands acted on
    /// that one.)
    #[test]
    fn put_away_takes_every_menu_over_its_window_and_no_other() {
        struct Looks(std::sync::mpsc::Sender<String>);
        impl View for Looks {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let choices = Menu::new("Look").open_with("Look…", "looks").item("Light", "light").item("Dark", "dark").checked(true);
                let send = self.0.clone();
                MenuBar::with(cx, vec![Menu::new("View").submenu(choices)], move |id, _| send.send(id.to_owned()).unwrap(), false).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let (send, received) = std::sync::mpsc::channel();
        let looks = |name: &'static str, send: std::sync::mpsc::Sender<String>| crate::open_window(crate::WindowOptions::new(name, 320.0, 200.0), move |_| Looks(send));
        let (window, other) = (looks("Looks", send.clone()), looks("Other", send));
        for window in [&window, &other] {
            crate::lint::drawn(window, |_| ());
        }
        assert!(asked(&window, |cx| open_submenu(cx, "looks")));
        asked(&other, |cx| context_menu(cx, Menu::new("Edit").item("Copy", "copy"), point(px(40.0), px(60.0)), |_, _| ()).is_some());
        let open = |window: &olo_interface::WindowHandle<Looks>| asked(window, |cx| open_menus(cx).iter().map(|m| m.title.to_string()).collect::<Vec<_>>());
        let titles = |titles: &[&'static str]| titles.iter().map(|t| crate::words::tr(t).to_owned()).collect::<Vec<_>>();
        assert_eq!((open(&window), open(&other)), (titles(&["View", "Look"]), titles(&["Edit"])));
        asked(&window, put_away);
        assert_eq!((open(&window), open(&other)), (Vec::new(), titles(&["Edit"])), "the menus over its window aren't all gone, or another window's went");
        assert!(received.try_recv().is_err(), "putting the menus away chose {:?}", received.try_recv());
        asked(&other, put_away);
        assert!(open(&other).is_empty(), "a context menu stayed");
        window.close();
        other.close();
    }

    /// A field's label names it for agents without its colon, as each
    /// language writes one: French's after a narrow space, Chinese's full
    /// width. Spotlight finds the field by its label either way. (Agent
    /// Armada's New Project named its colour field “Couleur d’accent ” in
    /// French and “强调色：” in Chinese, and a search for its words found
    /// neither.)
    #[test]
    fn a_labels_colon_is_no_part_of_its_fields_name_in_any_language() {
        struct Labelled;
        impl View for Labelled {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                use crate::widgets::MenuField;
                let field = |id: &'static str, label: &'static str| MenuField::new(id, vec![SharedString::from("Teal")], 0).label(label);
                div().size_full().flex().flex_col().gap(px(8.0)).p(px(12.0)).child(field("fr", "Couleur d’accent\u{202f}:")).child(field("zh", "强调色：")).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Labels", 420.0, 120.0), |_| Labelled);
        let names = crate::lint::drawn(&window, |cx| crate::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "ComboBox").filter_map(|n| n.name.map(|s| s.to_string())).collect::<Vec<_>>());
        assert_eq!(names, ["Couleur d’accent", "强调色"]);
        let found = crate::lint::drawn(&window, |cx| (crate::spotlight::show(cx, None, "Couleur d’accent\u{202f}:"), crate::spotlight::show(cx, None, "强调色")));
        assert_eq!(found, (true, true), "spotlight didn't find the fields by their labels");
        window.close();
    }

    #[test]
    fn the_chosen_item_covers_its_field_after_a_scale_change() {
        struct Form;
        impl View for Form {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                // The SSH Key field in Edit Host.
                div().size_full().pl(px(123.)).pt(px(110.)).child(crate::widgets::MenuField::new("key", vec!["Sample key".into()], 0).name("key").width(471.))
            }
        }
        let _lint = crate::lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Fields", 624., 160.), |_| Form);
        let text = |cx: &mut WindowCx| crate::review::drawn_text(cx).into_iter().find(|line| line.label == "Sample key").unwrap();
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            asked(&window, move |cx| cx.set_headless_scale(scale));
            crate::lint::until_drawn(&window, "the field scale", move |_, cx| cx.scale_factor() == scale);
            let (over, _) = field(&window, "key");
            let label = crate::lint::drawn(&window, text);
            click(&window, over.center());
            let ((anchor, _, offset), menu) = in_menu(&window, |popup, cx| (popup.put, LocalWindow::<MenuPopup>::of(cx).handle(cx))).expect("the field opened");
            asked(&menu, move |cx| cx.set_headless_scale(scale));
            crate::lint::until_drawn(&menu, "the menu scale", move |_, cx| cx.scale_factor() == scale);
            // Apply the integer coordinates the popup sends to Wayland.
            let x = ((f32::from(anchor.left()).trunc() + f32::from(offset.x).round()) * scale).round();
            let width = crate::lint::drawn(&menu, |cx| f32::from(cx.viewport_size().width));
            let past = x + (width * scale).round() - (f32::from(over.right()) * scale).round();
            assert!((0.0..=1.0).contains(&past), "menu past the field by {past} pixels at {scale}×");
            let y = ((f32::from(anchor.top()).trunc() + f32::from(offset.y).round()) * scale).round();
            let choice = crate::lint::drawn(&menu, text);
            assert_eq!(x + (choice.left * scale).round(), (label.left * scale).round(), "choice moved sideways at {scale}×");
            assert_eq!(y + (choice.baseline * scale).round(), (label.baseline * scale).round(), "choice moved vertically at {scale}×");
            press(&window, &["escape"]);
        }
        window.close();
    }

    /// A field asked to open below hangs its menu under itself, as wide
    /// as it is at the least, with its choice lit; the same field left as
    /// it is lays the choice over itself, as every form's does. Its
    /// headings stand over their choices after a line, agents read them
    /// as headings, and the arrow keys step over them. (Agent Armada's
    /// location field opened over the window's head and the menu bar:
    /// Ben, 2026-12-17, "it should open under where we click like you'd
    /// expect it to".)
    #[test]
    fn a_field_asked_to_open_below_hangs_its_menu_under_itself() {
        let _lint = crate::lint::Lint::new();
        let window = fields();
        let (below, says) = field(&window, "below");
        assert_eq!(says, "olo on alpha", "what it says for its choice");
        click(&window, below.center());
        let (put, wide) = in_menu(&window, |menu, cx| (menu.put, cx.viewport_size().width)).expect("the field opened its menu");
        // (Its field is the whole control: it has no label.)
        assert!(same(put.0, below) && (put.1, put.2) == (Corner::BottomLeft, point(px(0.0), px(0.0))), "not hung from the field's bottom left: {put:?} for a field at {below:?}");
        assert!(wide >= below.size.width, "{wide:?} wide under a field of {:?}", below.size.width);
        assert_eq!(read(&window).unwrap(), ["Helm", "-", "# alpha", "✓ olo", "jato", "# beta", "notes", "-", crate::words::tr("New Project…")]);
        assert_eq!(lit(&window).as_deref(), Some("olo"), "its choice lit as it opens");
        // What agents read of it: the headings, which can't be chosen.
        let (headings, roles) = headings(&window);
        assert_eq!(headings, [("alpha".to_owned(), false), ("beta".to_owned(), false)], "among {roles:?}");
        // Down from jato steps over "beta"; Return chooses, and it closes.
        press(&window, &["down", "down"]);
        assert_eq!(lit(&window).as_deref(), Some("notes"));
        press(&window, &["enter"]);
        assert!(gone(&window), "chosen from, it stays open");
        assert_eq!(seen(&window, |fields| fields.chose.clone()), ["below 3"]);

        // A command that names the field opens the same menu from the
        // same place, through the field's opener.
        let opened = |window: &olo_interface::WindowHandle<Fields>| {
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |fields, cx| {
                let _ = tx.send(fields.opener.open(cx));
            });
            rx.recv_timeout(HANG_GUARD).expect("the window answers")
        };
        assert!(opened(&window), "the opener says the field isn't in the window");
        let put = in_menu(&window, |menu, _| menu.put).expect("the opener opened the field's menu");
        assert!(same(put.0, below) && put.1 == Corner::BottomLeft, "the opener hung the menu at {put:?} for a field at {below:?}");
        assert_eq!(lit(&window).as_deref(), Some("olo"));
        press(&window, &["escape"]);
        assert!(gone(&window));

        // Left as fields are: the choice over the field, its words on the
        // field's (up by the rows over it, left by the check column).
        let (over, _) = field(&window, "over");
        click(&window, over.center());
        let (anchor, corner, offset) = in_menu(&window, |menu, _| menu.put).expect("the field opened its menu");
        assert!(same(anchor, over) && corner == Corner::TopLeft, "{anchor:?} {corner:?}");
        // (Over "olo": Helm, a line and the heading "alpha".)
        let over_it = 2.0 * ITEM_HEIGHT + SEPARATOR_HEIGHT;
        assert!(offset.y <= px(-over_it) && offset.y > px(-(over_it + ITEM_HEIGHT)) && offset.x < px(0.0), "the choice isn't over the field: {offset:?}");
        assert_eq!(lit(&window).as_deref(), Some("olo"));
        press(&window, &["escape"]);
        assert!(gone(&window));

        // A disabled field's opener opens nothing, as a press on it opens
        // nothing. (A command opened the menu of a field the app had
        // disabled, and what was chosen there went where the field was
        // disabled to keep the window from going.)
        for off in [true, false] {
            window.update(move |fields, cx| {
                fields.off = off;
                cx.invalidate();
            });
            crate::lint::drawn(&window, |_| ());
            assert_eq!(opened(&window), !off, "a field disabled ({off}) and its opener");
            assert_eq!(asked(&window, shown).is_some(), !off, "a field disabled ({off}) and its menu");
        }
        press(&window, &["escape"]);
        assert!(gone(&window));

        // With the field out of the window its opener opens nothing, and
        // says so: the app shows what holds the field first.
        window.update(|fields, cx| {
            fields.hid = true;
            cx.invalidate();
        });
        crate::lint::drawn(&window, |_| ());
        assert!(!opened(&window), "the opener opened a field the window doesn't show");
        assert!(asked(&window, shown).is_none(), "a menu opened for a field that isn't there");
        window.close();
    }

    /// Typing in an open menu goes to the item whose name starts so, and
    /// lights it: it chooses nothing, and takes no key a menu acted on
    /// before. Return and Space still choose the lit item, a space
    /// inside a name is part of the name, and a key with Ctrl or ⌘ held
    /// moves nothing. Notes, headings and items that can't be chosen are
    /// never gone to. (An open menu took the arrows, Return, Space and
    /// Escape, and no other key.)
    #[test]
    fn typing_in_an_open_menu_lights_the_item_and_chooses_nothing() {
        crate::test_language::in_language("en", || {
            struct Typed;
            impl View for Typed {
                type Message = ();

                fn body(&mut self, _: &mut Cx<Self>) -> Element {
                    div().size_full().into_element()
                }
            }
            let _lint = crate::lint::Lint::new();
            let window = crate::open_window(crate::WindowOptions::new("Typed", 320.0, 200.0), |_| Typed);
            let chosen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let open = |menu: Menu| {
                let chosen = chosen.clone();
                asked(&window, move |cx| {
                    let at = Bounds { origin: point(px(20.0), px(20.0)), size: size(px(80.0), px(24.0)) };
                    popup(cx, menu, at, Corner::BottomLeft, move |command, _| chosen.lock().unwrap().push(command.to_owned())).is_some()
                })
            };
            // (Read once the window has taken what was sent it before.)
            let chose = || {
                asked(&window, |_| ());
                std::mem::take(&mut *chosen.lock().unwrap())
            };

            // Commands with their keys shown. The letter beside Cut is no
            // shortcut while the menu is open, as it never was: it starts no
            // item's name, so nothing is lit and nothing chosen.
            assert!(open(Menu::new("Edit").item("Copy", "copy").key("c").item("Cut", "cut").key("x").separator().item("Close", "close")));
            press(&window, &["x"]);
            assert_eq!(lit(&window), None, "a letter no name starts with lit something");
            press(&window, &["c"]);
            assert_eq!(lit(&window).as_deref(), Some("Copy"));
            // The same letter again: the next that starts with it.
            typed(&window, &["c", "c"]);
            assert_eq!(lit(&window).as_deref(), Some("Cut"));
            typed(&window, &["c", "c", "c"]);
            assert_eq!(lit(&window).as_deref(), Some("Close"));
            // A key no item starts with, and keys held with Ctrl, ⌘ or Alt
            // (a shortcut's, which an open menu never took): nothing moves.
            press(&window, &["z", "ctrl-c", "cmd-x", "alt-n"]);
            assert_eq!(lit(&window).as_deref(), Some("Close"));
            assert!(chose().is_empty() && asked(&window, shown).is_some(), "typing chose something or closed the menu");
            in_menu(&window, |menu, cx| menu.close(cx));

            // What can't be chosen is never gone to: an item that's off, a
            // heading, a note.
            assert!(open(Menu::new("Edit").item("Paste", "paste").enabled(false).heading("Places").note("Pending").item("Close", "close").separator().item("Quit", "quit").note("Pending")));
            press(&window, &["p"]);
            assert_eq!(lit(&window), None, "went to Paste, Places or Pending");
            press(&window, &["end"]);
            assert_eq!(lit(&window).as_deref(), Some("Quit"));
            press(&window, &["home"]);
            assert_eq!(lit(&window).as_deref(), Some("Close"));
            assert!(chose().is_empty());
            press(&window, &["enter"]);
            assert_eq!(chose(), ["close"]);
            assert!(gone(&window));

            // A space inside a name being typed is part of the name.
            assert!(open(Menu::new("New").item("New Project…", "project").item("New Terminal", "terminal")));
            typed(&window, &["n", "e", "w", "space", "t"]);
            assert_eq!(lit(&window).as_deref(), Some("New Terminal"));
            assert!(chose().is_empty(), "the space chose");
            // One that goes on with no name chooses, as Space did.
            press(&window, &["space"]);
            assert_eq!(chose(), ["terminal"]);
            assert!(gone(&window));

            // A menu of numbers: a digit lights and never chooses; Return does.
            assert!(open(Menu::new("Size").item("1", "one").item("2", "two").item("12", "twelve")));
            press(&window, &["2"]);
            assert_eq!((lit(&window).as_deref(), chose().len()), (Some("2"), 0));
            in_menu(&window, |menu, cx| menu.close(cx));
            assert!(open(Menu::new("Size").item("1", "one").item("2", "two").item("12", "twelve")));
            typed(&window, &["1", "2"]);
            assert_eq!(lit(&window).as_deref(), Some("12"));
            press(&window, &["enter"]);
            assert_eq!(chose(), ["twelve"]);
            window.close();
        });
    }

    /// A field of several keeps its menu open while its checks are
    /// turned: by a click on a row, by Return and Space on the lit row,
    /// and by what agents and tests choose with. Each change builds on
    /// the one before, though the field the menu opened from was drawn
    /// before the first. The item that turns them all on and the one
    /// that says none are checked as they are so. Shut, the field says
    /// the names where they fit and how many of how many where they
    /// don't. (A kit menu closed on every choice: three leads were three
    /// trips to the menu.)
    #[test]
    fn a_field_of_several_keeps_its_menu_open_while_its_checks_are_turned() {
        crate::test_language::in_language("en", || {
            let _lint = crate::lint::Lint::new();
            let window = fields();
            let drawn = |window: &olo_interface::WindowHandle<Fields>| crate::lint::drawn(window, crate::review::drawn_parts).texts.into_iter().map(|t| t.label.to_string()).collect::<Vec<_>>();
            // Two of three: their names in the wide one, the count in the narrow.
            let said = drawn(&window);
            assert!(said.iter().any(|t| t == "olo-lead, notes-lead") && said.iter().any(|t| t == "2 of 3"), "{said:?}");
            assert_eq!(field(&window, "narrow").1, "olo-lead, notes-lead", "what agents read of the narrow one");

            let (wide, _) = field(&window, "wide");
            click(&window, wide.center());
            assert_eq!(in_menu(&window, |menu, _| (menu.put.0, menu.put.1)), Some((wide, Corner::BottomLeft)));
            assert_eq!(read(&window).unwrap(), ["All Leads", "No Leads", "-", "✓ olo-lead", "jato-lead", "✓ notes-lead"]);
            // A click on jato-lead's row, in the menu's own window, where
            // the menu drew it.
            let row = menu_nodes(&window).expect("the field opened its menu").into_iter().find(|n| n.role == "MenuItem" && n.name.as_deref() == Some("jato-lead")).expect("jato-lead's row");
            let row = point(px(row.x + row.width / 2.0), px(row.y + row.height / 2.0));
            for down in [true, false] {
                in_menu(&window, move |_, cx| cx.headless_button(row, MouseButton::Left, down)).unwrap().recv_timeout(HANG_GUARD).expect("the display took the button");
            }
            assert_eq!(read(&window).expect("the menu closed on a check"), ["✓ All Leads", "No Leads", "-", "✓ olo-lead", "✓ jato-lead", "✓ notes-lead"]);
            assert!(drawn(&window).iter().any(|t| t == "All Leads"), "all on, the field says so");
            // The next, as agents choose: off olo-lead, with jato-lead still on.
            assert!(asked(&window, |cx| choose_shown(cx, "0")));
            assert_eq!(read(&window).expect("the menu closed on a check"), ["All Leads", "No Leads", "-", "olo-lead", "✓ jato-lead", "✓ notes-lead"]);
            assert!(asked(&window, |cx| choose_shown(cx, "none")));
            assert_eq!(read(&window).unwrap(), ["All Leads", "✓ No Leads", "-", "olo-lead", "jato-lead", "notes-lead"]);
            assert!(drawn(&window).iter().filter(|t| *t == "No Leads").count() == 2, "none on, both fields say so");
            // Typed to, a row is lit: Return turns it and the menu stays, and
            // Space turns it back.
            typed(&window, &["j"]);
            press(&window, &["enter"]);
            assert_eq!(read(&window).expect("the menu closed on Return"), ["All Leads", "No Leads", "-", "olo-lead", "✓ jato-lead", "notes-lead"]);
            press(&window, &["space"]);
            assert_eq!(read(&window).expect("the menu closed on Space"), ["All Leads", "✓ No Leads", "-", "olo-lead", "jato-lead", "notes-lead"]);
            typed(&window, &["a"]);
            press(&window, &["enter"]);
            assert_eq!(read(&window).unwrap(), ["✓ All Leads", "No Leads", "-", "✓ olo-lead", "✓ jato-lead", "✓ notes-lead"]);
            press(&window, &["escape"]);
            assert!(gone(&window), "Escape leaves it open");
            let (turned, sets) = seen(&window, |fields| (fields.turned.clone(), fields.sets.clone()));
            assert_eq!(turned, [1, 0, crate::widgets::NONE_CHOSEN, 1, 1, crate::widgets::ALL_CHOSEN]);
            assert_eq!(sets, [vec![true, true, true], vec![false, true, true], vec![false, false, false], vec![false, true, false], vec![false, false, false], vec![true, true, true]]);
            window.close();
        });
    }
}

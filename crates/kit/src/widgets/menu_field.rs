//! BMenuField: an optional label and a raised field showing the current
//! choice; a click opens the choices as a menu with the current one over
//! the field (as BeOS and macOS do), and choosing one changes it. A field
//! in a head row or a tool bar opens its menu under itself instead
//! ([`MenuField::opens_below`]), under headings where its choices have
//! them ([`MenuField::headings`]), and can say more for its choice than
//! the menu's words ([`MenuField::said`]).
//!
//! Its menu can say something of each choice at its right ([`MenuField::details`]:
//! "3 of 5 running"), and end with commands of its own after a line
//! ([`MenuField::actions`]: "New Project…"), as a BeOS pop-up's menu could
//! hold any item; with no choices it says what there is instead
//! ([`MenuField::empty`]: "No Project"), and opens on its commands alone.
//!
//! Closed, it can carry a count at its right, before its drop-down mark
//! ([`MenuField::mark`]: how many of the choices not shown need the
//! person), drawn as a tab's count is, with a tip of its own.
//!
//! A choice can have a colour ([`MenuField::swatches`]: a project's
//! accent colour, or a colour to choose): a chip before it in the menu,
//! as [`Menu::swatch`] draws one, and before it in the closed field.
//!
//! Or several choices ([`MenuField::many`]): the field says those chosen
//! ("Weekly, Weekly Fable"; how many of how many where their names don't
//! fit), and its menu opens under it with what none chosen means first,
//! then each choice checked or not; choosing one turns it on or off, and
//! the menu stays open for the next. One row however many there are, as
//! long as they come (a Token Manager's quotas: Ben, 2026-11-13, his ran out
//! of the window as a row of check boxes).

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use olo_interface::{Bounds, ContentMask, Element, FontWeight, Hsla, IntoElement, Painter, PathBuilder, Pixels, SharedString, WindowCx, point, px};
use olo_kit_base::metrics as m;

use super::control::{Control, control};
use crate::menu::{DetailText, MenuItem};
use crate::{Menu, agent, menu, style, theme};

/// Where the controls of a column of labelled ones begin: the widest of
/// `labels` as they're shown, in the language chosen, and the gap after
/// it. Give each of the column's fields this `divider`, so their fields
/// line up whatever the language (a fixed divider lets a longer label
/// push its own field over, out of line with the rest).
pub fn divider_for(labels: &[&str]) -> f32 {
    labels.iter().map(|l| f32::from(style::text_width(crate::words::of_text(l), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil()).fold(0.0, f32::max) + m::LABEL_GAP
}

/// Labelled menu fields set one under another in a form, lined up: each
/// given the divider of the widest of their labels as shown (in the
/// person's language) and the gap after it (the wider one of
/// [`MenuField::label_shown_open`] where they have it), so their fields
/// begin on one edge, at least `least` in (the column's own, where other
/// fields under them have one). A form's pop-ups each begun after their
/// own label began at as many places as there were labels ("one edge,
/// after the longest label; the kit's forms to offer": Opus 5.5's look at
/// Preferences, 2026-11-20). Fields without a label are as they were.
pub fn line_up(fields: Vec<MenuField>, least: f32) -> Vec<MenuField> {
    let divider = fields.iter().map(MenuField::label_width).fold(least, f32::max);
    fields.into_iter().map(|f| if f.label.is_some() { f.divider(divider) } else { f }).collect()
}

type OnChange = Rc<dyn Fn(&usize, &mut WindowCx)>;
type Open = Rc<dyn Fn(Bounds<Pixels>, &mut WindowCx)>;

/// Opens a field's menu from the app's code, as a press on the field
/// does: for a command that names the field (Agent Armada's "Switch
/// Project…" opens its location field). The app keeps one, gives it to
/// the field each time it builds it ([`MenuField::opener`]), and calls
/// [`Opener::open`] from the command.
#[derive(Clone, Default)]
pub struct Opener(Rc<Opening>);

#[derive(Default)]
struct Opening {
    /// Where the field was last drawn, in the window.
    at: Cell<Option<Bounds<Pixels>>>,
    /// What opens its menu from there, as the field was last built, and
    /// that field's element: gone once the window is built without it.
    field: RefCell<Option<(Open, Weak<()>)>>,
}

impl Opener {
    pub fn new() -> Opener {
        Opener::default()
    }

    /// Opens the menu where a press on the field opens it. False where
    /// the window doesn't show the field (a sidebar that holds it is
    /// hidden): show it first, then open it once the window has drawn
    /// (`WindowCx::flush_then`). Also returns false for a disabled field
    /// without opening anything.
    pub fn open(&self, cx: &mut WindowCx) -> bool {
        let field = self.0.field.borrow().as_ref().filter(|(_, shown)| shown.strong_count() > 0).map(|(open, _)| open.clone());
        match (field, self.0.at.get()) {
            (Some(open), Some(at)) => {
                open(at, cx);
                true
            }
            _ => false,
        }
    }
}
type OnCommand = Rc<dyn Fn(&str, &mut WindowCx)>;
type OnChosen = Rc<dyn Fn(&[bool], &mut WindowCx)>;

pub struct MenuField {
    id: SharedString,
    label: Option<SharedString>,
    /// What agents (and the settings index) call it when it shows no
    /// label of its own (`name`).
    name: Option<SharedString>,
    quiet: bool,
    /// On the desktop's ground ([`MenuField::on_desktop`]).
    desktop: bool,
    desktop_color: Option<[u8; 3]>,
    divider: Option<f32>,
    /// Its label still in view while its menu is open
    /// ([`MenuField::label_shown_open`]).
    label_open: bool,
    options: Vec<SharedString>,
    selected: usize,
    notify_reselect: bool,
    width: Option<f32>,
    /// What it may come to show that isn't among its options now
    /// (`room_for`).
    room: Vec<SharedString>,
    enabled: bool,
    on_change: Option<OnChange>,
    /// Several chosen ([`MenuField::many`]): which, and what none means.
    many: Option<(Vec<bool>, SharedString)>,
    /// What its menu says at each choice's right ([`MenuField::details`]).
    details: Vec<Option<DetailText>>,
    /// Commands after its choices ([`MenuField::actions`]), and what gets them.
    actions: Option<(Menu, OnCommand)>,
    /// What it says with no choices ([`MenuField::empty`]).
    empty: Option<SharedString>,
    tip: Option<SharedString>,
    /// A count at its right ([`MenuField::mark`]): its figures, its fill, its tip.
    mark: Option<(SharedString, olo_theme::Rgba, SharedString)>,
    /// Its menu opens under it ([`MenuField::opens_below`]).
    below: bool,
    /// What opens its menu from the app's code ([`MenuField::opener`]).
    opener: Option<Opener>,
    /// Headings in its menu, each with the choice it stands over
    /// ([`MenuField::headings`]).
    headings: Vec<(usize, SharedString)>,
    /// The choices with a line before them ([`MenuField::parted`]).
    lines: Vec<usize>,
    /// What it says for its choice in place of the menu's words
    /// ([`MenuField::said`]).
    said: Option<SharedString>,
    /// What it says where `said` doesn't fit ([`MenuField::said_short`]).
    short: Option<SharedString>,
    /// Several: the item that turns every choice on ([`MenuField::all`]).
    all: Option<SharedString>,
    /// Several: what gets the choices that are on, after each change
    /// ([`MenuField::on_chosen`]).
    on_chosen: Option<OnChosen>,
    /// A colour for each choice that has one, and its name
    /// ([`MenuField::swatches`]).
    swatches: Vec<Option<(olo_theme::Rgba, SharedString)>>,
    /// What agents read as its value ([`MenuField::read_as`]).
    read_as: Option<SharedString>,
}

/// What a field of several hands its `on_change` for the item that says
/// what none chosen means: none chosen.
pub const NONE_CHOSEN: usize = usize::MAX;

/// What a field of several hands its `on_change` for the item that turns
/// every choice on ([`MenuField::all`]).
pub const ALL_CHOSEN: usize = usize::MAX - 1;

impl MenuField {
    pub fn new(id: impl Into<SharedString>, options: Vec<SharedString>, selected: usize) -> MenuField {
        // (Choices written in the code are in the person's language.)
        let options = if crate::words::current().code == "en" {
            if crate::words::recording() {
                for o in options.iter().filter_map(|o| o.as_static()) {
                    crate::words::note(o);
                }
            }
            options
        } else {
            options.into_iter().map(crate::words::of).collect()
        };
        MenuField {
            id: id.into(),
            label: None,
            name: None,
            quiet: false,
            desktop: false,
            desktop_color: None,
            divider: None,
            label_open: false,
            options,
            selected,
            notify_reselect: false,
            width: None,
            room: Vec::new(),
            enabled: true,
            on_change: None,
            many: None,
            details: Vec::new(),
            actions: None,
            empty: None,
            tip: None,
            mark: None,
            below: false,
            opener: None,
            headings: Vec::new(),
            lines: Vec::new(),
            said: None,
            short: None,
            all: None,
            on_chosen: None,
            swatches: Vec::new(),
            read_as: None,
        }
    }

    /// A unit picker beside a number field. Supply count patterns such
    /// as `("{n} hour", "{n} hours")`. The number changes the wording
    /// without moving the controls beside it.
    pub fn units(id: impl Into<SharedString>, options: &[(&'static str, &'static str)], selected: usize, number: u64) -> Self {
        let mut labels = Vec::with_capacity(options.len());
        let mut room = Vec::new();
        for &(one, other) in options {
            let (label, forms) = crate::words::unit_forms(number, one, other);
            labels.push(label.into());
            room.extend(forms.into_iter().map(SharedString::from));
        }
        Self::new(id, labels, selected).room_for(room)
    }

    /// Also notify when the displayed fallback is explicitly selected.
    pub fn notify_reselect(mut self, on: bool) -> Self {
        self.notify_reselect = on;
        self
    }

    /// A field of several choices, those `chosen` on (one for each of
    /// `options`), `none` what it says with none (its menu's first item).
    /// `on_change` gets the choice to turn on or off, or [`NONE_CHOSEN`].
    ///
    /// Its menu stays open while its checks are turned on and off (a
    /// click elsewhere or Escape puts it away), so three choices are one
    /// trip to the menu. What handles a change must not go by what was
    /// chosen when the field was last drawn, which is the menu's first
    /// change behind by its second: take the whole set from
    /// [`Self::on_chosen`], or act on the app's own state in `on_change`.
    pub fn many(id: impl Into<SharedString>, options: Vec<SharedString>, chosen: Vec<bool>, none: impl Into<SharedString>) -> MenuField {
        MenuField { many: Some((chosen, crate::words::of(none))), ..MenuField::new(id, options, NONE_CHOSEN) }
    }

    /// Several: an item before `none` that turns every choice on, checked
    /// while they all are, and what the field says then ("All Leads").
    /// `on_change` gets [`ALL_CHOSEN`] for it.
    pub fn all(mut self, text: impl Into<SharedString>) -> Self {
        self.all = Some(crate::words::of(text));
        self
    }

    /// Several: gets which choices are on after each change, one for
    /// each option, in their order.
    pub fn on_chosen(mut self, f: impl Fn(&[bool], &mut WindowCx) + 'static) -> Self {
        self.on_chosen = Some(Rc::new(f));
        self
    }

    /// Its menu opens under it, as a menu hung from a button does, at
    /// least as wide as the field, its current choice checked and lit.
    /// For a field in a head row or a tool bar, and for one whose menu
    /// has headings or commands: laid over the field with the current
    /// choice on it, such a menu covers what is above the field, and
    /// opens somewhere else each time the choice changes. A field in a
    /// form keeps the current choice over itself. (A field of several
    /// always opens under.)
    pub fn opens_below(mut self) -> Self {
        self.below = true;
        self
    }

    /// What the app opens its menu with from a command ([`Opener`]).
    pub fn opener(mut self, opener: &Opener) -> Self {
        self.opener = Some(opener.clone());
        self
    }

    /// Headings in its menu: each `(i, heading)` stands over choice `i`
    /// and those after it, until the next. Choices before the first
    /// heading are under none, and a line parts them from it (the Helm,
    /// then each host over its projects). The keys and the pointer skip
    /// a heading, and agents read it as one.
    pub fn headings(mut self, headings: impl IntoIterator<Item = (usize, SharedString)>) -> Self {
        self.headings = headings.into_iter().collect();
        self
    }

    /// Lines in its menu, one before each of these choices: for groups
    /// that need no heading ("This Computer: German" in Preferences, then
    /// the layouts by name).
    pub fn parted(mut self, before: impl IntoIterator<Item = usize>) -> Self {
        self.lines = before.into_iter().collect();
        self
    }

    /// What the closed field says for its choice, where that is more
    /// than the menu's words: "olo on harbor" for the choice "olo"
    /// under its host's heading. Agents read it as the field's value.
    pub fn said(mut self, text: impl Into<SharedString>) -> Self {
        self.said = Some(text.into());
        self
    }

    /// What the closed field says where [`Self::said`]'s words don't
    /// fit it: a shorter form of them, whole ("olo" for "olo on
    /// harbor"), in place of the long form cut with an ellipsis. The
    /// long form is its tip there, as a cut text's whole is, and agents
    /// read the long form as its value at every width.
    pub fn said_short(mut self, text: impl Into<SharedString>) -> Self {
        self.short = Some(text.into());
        self
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(crate::words::of(label));
        self
    }

    /// What it's called: its label, else its `name` (an undo step's name,
    /// the settings index's).
    pub fn title(&self) -> Option<SharedString> {
        self.label.clone().or_else(|| self.name.clone())
    }

    /// Its name for agents, with no label shown: a field in a grid, named
    /// by its row and column ("Processors in Power Saver").
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(crate::words::of_name(name));
        self
    }

    /// It stands on the desktop, not on a panel (the login screen's): its
    /// label in the ink of the words there, light in either look.
    pub fn on_desktop(mut self) -> Self {
        self.desktop = true;
        self
    }

    /// Keep a label on a solid desktop readable even on a light background.
    pub fn on_desktop_color(mut self, color: [u8; 3]) -> Self {
        self.desktop_color = Some(color);
        self.on_desktop()
    }

    /// Its label quiet, as facts' are (a field set among them, its
    /// choice on their values' line with [`Self::divider`]).
    pub fn quiet_label(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Where the field starts after the label (lining fields up), at the
    /// least: a wider label (another language's) pushes it over.
    pub fn divider(mut self, x: f32) -> Self {
        self.divider = Some(x);
        self
    }

    /// Its label stays in view while its menu is open: the field starts
    /// far enough after the label that the menu, which opens with the
    /// chosen item's words on the field's (its check column to their
    /// left), stops short of it. For a lone field, as on Camera's bar, or
    /// a few under one another ([`line_up`]), as on the login screen; a
    /// form's fields line up by their `divider` instead.
    pub fn label_shown_open(mut self) -> Self {
        self.label_open = true;
        self
    }

    pub fn width(mut self, w: f32) -> Self {
        self.width = Some(w);
        self
    }

    /// As wide as these would need too: what it may come to show that
    /// isn't among its options yet, so the field (and what's beside it)
    /// stays where it is when it does (Preferences' keyboard profile,
    /// "Mac" till a shortcut is changed, then "Mac (Customized)").
    pub fn room_for(mut self, texts: impl IntoIterator<Item = SharedString>) -> Self {
        self.room.extend(texts);
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    /// Gets the index chosen (`cx.msg_with(|i: &usize| Msg::Chose(*i))`).
    pub fn on_change(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }

    /// What its menu says at the right of each choice, one for each
    /// (in order; none for a choice with nothing to say): quiet, its
    /// last word in a tone where it has one ("3 of 5 running · 2 need
    /// you"). The field shows the choice alone.
    pub fn details(mut self, details: Vec<Option<DetailText>>) -> Self {
        self.details = details;
        self
    }

    /// Commands its menu ends with, after a line under its choices (a
    /// pop-up of projects' "New Project…", "Rename Project…"): `menu`'s
    /// items, each with its own command (never a bare number: those are
    /// its choices'), which `on_command` gets. Agents read them in the
    /// menu, as they read the choices.
    pub fn actions(mut self, menu: Menu, on_command: impl Fn(&str, &mut WindowCx) + 'static) -> Self {
        self.actions = Some((menu, Rc::new(on_command)));
        self
    }

    /// What it says, dimmed, with no choices ("No Project"); its menu
    /// then holds its [`Self::actions`] alone.
    pub fn empty(mut self, text: impl Into<SharedString>) -> Self {
        self.empty = Some(crate::words::of(text));
        self
    }

    /// A tip, once the pointer rests on it (what its choice stands for,
    /// in more words than fit).
    pub fn tip(mut self, text: impl Into<SharedString>) -> Self {
        self.tip = Some(text.into());
        self
    }

    /// A count on the closed field, at its right before its drop-down
    /// mark: `figures` in a disc of `fill`, as a tab's count is drawn
    /// (`TabView::badges`), `tip` what it counts, in words, its own tip
    /// where the pointer rests on it and what agents read of it (a
    /// project picker's "2 other projects need you"). The choice is cut
    /// short before it, never under it.
    pub fn mark(mut self, figures: impl Into<SharedString>, fill: olo_theme::Rgba, tip: impl Into<SharedString>) -> Self {
        self.mark = Some((figures.into(), fill, tip.into()));
        self
    }

    /// A colour for each choice (in order; none for a choice without
    /// one), with its name: a chip before the choice in the menu, in the
    /// icons' column (`Menu::swatch_named`, its name the row's value to
    /// agents), and before the closed field's choice, which then starts
    /// a chip's column and a gap later. The chip keeps its colour in a
    /// dimmed field. A choice with none shows no chip, its words where
    /// they always start; the field is as wide as the widest choice with
    /// a chip's room. (One choice at a time: a field of several shows no
    /// chips.)
    pub fn swatches(mut self, swatches: Vec<Option<(olo_theme::Rgba, SharedString)>>) -> Self {
        self.swatches = swatches;
        self
    }

    /// What agents read as its value, where that says more than the
    /// field shows: "Cedar Market on This Computer, Teal" for a field
    /// that shows the project's chip and "Cedar Market on This Computer".
    pub fn read_as(mut self, value: impl Into<SharedString>) -> Self {
        self.read_as = Some(value.into());
        self
    }
}

/// A chip's column and the gap after it, before a choice's words.
const CHIP_ROOM: f32 = menu::ICON_SIZE + menu::ICON_GAP;

/// How wide a [`MenuField::mark`] saying `figures` is, with its gap from the choice.
fn mark_width(figures: &str) -> f32 {
    m::MARK_GAP + style::count_width(figures)
}

impl MenuField {
    /// The width of the label and the widest choice before a width is set.
    pub fn natural_width(&self) -> f32 {
        (self.label_width() + self.choice_width()).ceil()
    }

    fn choice_width(&self) -> f32 {
        let font = style::ui_font(FontWeight::NORMAL);
        let widest = self
            .options
            .iter()
            .chain(self.many.as_ref().map(|(_, none)| none))
            .chain(&self.all)
            .chain(&self.said)
            .chain(&self.room)
            .chain(&self.empty)
            .map(|o| f32::from(style::text_width(o.clone(), style::PLAIN_SIZE, font.clone())))
            .fold(0.0, f32::max);
        let marked = self.mark.as_ref().map_or(0.0, |(figures, _, _)| mark_width(figures));
        let chips = if self.many.is_none() && self.swatches.iter().any(Option::is_some) { CHIP_ROOM } else { 0.0 };
        m::TEXT_INSET + chips + widest + marked + 12.0 + 18.0
    }

    fn label_width(&self) -> f32 {
        // (A divider given is where the field starts at the least: a
        // label wider than it, as a translation can be, pushes the field
        // over rather than being drawn under it.)
        match &self.label {
            Some(l) => {
                let gap = if self.label_open { crate::menu::POPUP_REACH + m::TIGHT } else { m::LABEL_GAP };
                let own = f32::from(style::text_width(l.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + gap;
                self.divider.map_or(own, |d| d.max(own))
            }
            None => 0.0,
        }
    }
}

impl IntoElement for MenuField {
    fn into_element(self) -> Element {
        let label_w = self.label_width();
        let width = self.width.unwrap_or_else(|| (label_w + self.choice_width()).ceil());
        // What it says, and for several, how many of them are on: what
        // it says where their names don't fit.
        let (current, counted) = match &self.many {
            Some((chosen, none)) => {
                let on: Vec<&str> = self.options.iter().zip(chosen).filter(|(_, c)| **c).map(|(o, _)| o.as_ref()).collect();
                match &self.all {
                    _ if on.is_empty() => (none.clone(), None),
                    Some(all) if on.len() == self.options.len() => (all.clone(), None),
                    _ => (SharedString::from(on.join(", ")), Some(SharedString::from(crate::tr!("{} of {}", on.len(), self.options.len())))),
                }
            }
            None => (self.options.get(self.selected).map(|o| self.said.clone().unwrap_or_else(|| o.clone())).or_else(|| self.empty.clone()).unwrap_or_default(), None),
        };
        // (Its empty text dimmed, as a field's hint is: no choice is shown.)
        let unchosen = self.many.is_none() && self.options.get(self.selected).is_none() && self.empty.is_some();
        let (details, actions, tip) = (self.details.clone(), self.actions.clone(), self.tip.clone());
        let many = self.many.clone();
        let (below, headings, lines, all, on_chosen) = (self.below, self.headings.clone(), self.lines.clone(), self.all.clone(), self.on_chosen.clone());
        let in_short = counted.clone().or_else(|| self.short.clone().filter(|_| self.said.is_some() && self.options.get(self.selected).is_some()));
        let label = self.label.clone();
        let name = self.label.clone().map(|l| SharedString::from(crate::words::label_name(&l).to_owned())).or_else(|| self.name.clone()).unwrap_or_default();
        let (options, selected, on_change) = (self.options.clone(), self.selected, self.on_change.clone());
        let notify_reselect = self.notify_reselect;
        let id = self.id.clone();
        let shown = current.clone();
        let (quiet, desktop, ground) = (self.quiet, self.desktop, self.desktop_color);
        let mark = self.mark.clone();
        let swatches = if many.is_some() { Vec::new() } else { self.swatches.clone() };
        // (The closed field's chip: its choice's colour. A dimmed field is faded whole in a
        // light look, and its chip is drawn at its full colour through that.)
        let chip = swatches.get(selected).cloned().flatten();
        let chip_fade = (!self.enabled && !super::buttons::dims_itself()).then_some(1.0 / olo_interface::DISABLED_OPACITY);
        let chip_look = chip.clone();
        // (For its opener: where it is, and that this element is the
        // window's.)
        let built = Rc::new(());
        let place = self.opener.as_ref().map(|opener| (opener.0.clone(), built.clone()));
        let field = control(self.id.clone(), width, m::CONTROL_HEIGHT, move |g, r, s| {
            if let Some((opening, _)) = &place {
                opening.at.set(Some(r));
            }
            let p = theme::palette();
            let color = if s.enabled { style::c(p.panel_text) } else { style::disabled_text(&p) };
            let label_color = if desktop {
                style::c(ground.map_or(p.desktop_text, |[r, g, b]| olo_theme::readable(p.desktop_text, [r, g, b, 255], 4.5)))
            } else if quiet || !s.enabled {
                style::disabled_text(&p)
            } else {
                color
            };
            let value_color = if unchosen && s.enabled {
                // The hint has to read at both ends of the gradient.
                let [top, bottom] = field_gradient(&p);
                style::secondary_on(&p, if p.is_dark() { top } else { bottom })
            } else {
                color
            };
            let named = label.as_ref().map(|l| style::label(g, r.left(), r.center().y, style::Align::Left, l.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), label_color));
            let field = field_bounds(r, label_w);
            let inside = paint_field(g, field, color, &p, s.enabled);
            // (Cut short with "…" when the field is narrower than its
            // choice: it's no wider than what it's in.)
            // (Its words inset from its frame's edge as that's drawn, on
            // its device pixel, as a text field's are from its box's: from
            // where the edge would be between pixels, they stood a pixel
            // left of a text field's under them at 1.25× and 1.75×.)
            let mut left = style::snap_coord(g, inside.left()) + px(m::TEXT_INSET);
            if let Some((fill, _)) = &chip {
                // (On its words' capitals' middle, as a menu's chip is on its label's.)
                let caps = style::baseline_at(g, field.center().y, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0);
                let r = style::snap_centred(g, point(left + px(menu::ICON_SIZE / 2.0), caps), menu::ICON_SIZE - 2.0, menu::ICON_SIZE - 2.0);
                g.with_element_opacity(chip_fade, |g| style::paint_swatch(g, r, style::c(*fill), &p));
                left += px(CHIP_ROOM);
            }
            let mut room = inside.right() - left;
            // (Its count, at the right of where the choice goes; the choice
            // cut short before it.)
            if let Some((figures, fill, tip)) = &mark {
                let x = inside.right() - px(style::count_width(figures));
                let disc = g.with_element_opacity((!s.enabled).then_some(olo_interface::DISABLED_OPACITY), |g| {
                    style::count(g, x, field.center().y, figures, style::c(*fill), style::ink_on(*fill), (field.top(), field.bottom()))
                });
                crate::cut::note(g, tip.clone(), disc);
                g.agent(agent::Node { role: "Status", name: Some(tip.clone()), value: Some(figures.clone()), bounds: disc, enabled: true, ..Default::default() });
                room = disc.left() - px(m::MARK_GAP) - left;
            }
            let value = g.with_content_mask(Some(ContentMask { bounds: inside }), |g| {
                let font = style::ui_font(FontWeight::NORMAL);
                // (Several whose names don't fit: how many of them are
                // on, whole, not the first name and a half. Their names
                // are its tip, as a cut text's whole is. The same for
                // words given a shorter form.)
                match &in_short {
                    Some(counted) if style::text_width(shown.clone(), style::PLAIN_SIZE, font.clone()) > room => {
                        let at = style::label_fit(g, left, field.center().y, style::Align::Left, counted.clone(), style::PLAIN_SIZE, font, value_color, room);
                        crate::cut::note(g, shown.clone(), at);
                        at
                    }
                    _ => style::label_fit(g, left, field.center().y, style::Align::Left, shown.clone(), style::PLAIN_SIZE, font, value_color, room),
                }
            });
            // With the keyboard: its label underlined (the choice, when
            // it has none).
            if s.focused {
                super::buttons::focus_underline(g, named.unwrap_or(value), &p);
            }
        })
        .look((&self.label, &current, &counted, &self.short, (quiet, desktop, ground), label_w.to_bits(), unchosen, &self.mark, &chip_look))
        .shrinks()
        .focusable()
        .agent_value("ComboBox", name, self.read_as.clone().unwrap_or(current));
        let opener = self.opener.clone();
        // What opens its menu, from where the whole control is: a press
        // on it, and its opener.
        let open: Open = Rc::new(move |control: Bounds<Pixels>, cx: &mut WindowCx| {
            let field = field_bounds(control, label_w);
            let chosen = many.as_ref().map(|(chosen, _)| chosen);
            let on = |i: usize| chosen.is_some_and(|c| c.get(i).copied().unwrap_or(false));
            let mut menu = Menu::new(id.to_string());
            // Several: what turns them all on, then what none means, each
            // checked while it is so.
            if let Some((_, none)) = &many {
                if let Some(all) = &all {
                    menu = menu.item(all.to_string(), "all").checked(!options.is_empty() && (0..options.len()).all(on)).stays();
                }
                menu = menu.item(none.to_string(), "none").checked(!(0..options.len()).any(on)).stays().separator();
            }
            // The choices under their headings, each with what it says at
            // its right; then its commands after a line.
            // (The item that lies over the field when the menu opens
            // over it: the current choice's, else the last's.)
            let lying = selected.min(options.len().saturating_sub(1));
            let mut over = 0;
            for (i, o) in options.iter().enumerate() {
                if i > 0 && lines.contains(&i) {
                    menu = menu.separator();
                }
                for (n, (_, heading)) in headings.iter().enumerate().filter(|(_, (at, _))| *at == i) {
                    // (A line parts the choices under no heading from
                    // the first heading.)
                    if n == 0 && i > 0 {
                        menu = menu.separator();
                    }
                    menu = menu.heading(heading.to_string());
                }
                if i == lying {
                    over = menu.items.len();
                }
                menu = menu.item(o.to_string(), i.to_string()).checked(if many.is_some() { on(i) } else { i == selected });
                if let Some(Some((fill, colour))) = swatches.get(i) {
                    menu = menu.swatch_named(style::c(*fill), colour.clone());
                }
                if let Some(Some(detail)) = details.get(i) {
                    menu = match &detail.status {
                        Some((status, tone)) => menu.detail_status(detail.prefix.clone(), status.clone(), *tone),
                        None => menu.detail(detail.prefix.clone()),
                    };
                }
                if many.is_some() {
                    menu = menu.stays();
                }
            }
            if let Some((extra, _)) = &actions {
                if !options.is_empty() {
                    menu = menu.separator();
                }
                menu.items.extend(extra.items.iter().cloned());
            }
            let on_change = on_change.clone();
            let on_command = actions.as_ref().map(|(_, f)| f.clone());
            // Several: under the field, and open while its checks are
            // turned. The menu's own checks are what's chosen now: the
            // field it opened from was drawn before the first of them.
            if many.is_some() {
                let (on_chosen, total) = (on_chosen.clone(), options.len());
                let kept: menu::OnKept = Rc::new(move |command, menu, cx| {
                    let picked = match command {
                        "all" => ALL_CHOSEN,
                        "none" => NONE_CHOSEN,
                        choice => match choice.parse::<usize>() {
                            Ok(i) => i,
                            Err(_) => return,
                        },
                    };
                    let mut chosen = vec![false; total];
                    for item in &mut menu.items {
                        let MenuItem::Action(a) = item else { continue };
                        // (Its commands are never bare numbers, and never stay.)
                        let Some(i) = a.command.parse::<usize>().ok().filter(|_| a.stays) else { continue };
                        a.checked = match picked {
                            ALL_CHOSEN => true,
                            NONE_CHOSEN => false,
                            turned => a.checked != (turned == i),
                        };
                        if let Some(c) = chosen.get_mut(i) {
                            *c = a.checked;
                        }
                    }
                    let (every, any) = (total > 0 && !chosen.contains(&false), chosen.contains(&true));
                    for item in &mut menu.items {
                        match item {
                            MenuItem::Action(a) if a.stays && a.command == "all" => a.checked = every,
                            MenuItem::Action(a) if a.stays && a.command == "none" => a.checked = !any,
                            _ => {}
                        }
                    }
                    if let Some(f) = &on_change {
                        f(&picked, cx);
                    }
                    if let Some(f) = &on_chosen {
                        f(&chosen, cx);
                    }
                });
                menu::popup_hung(cx, menu, field, None, Some(kept), move |command, cx| {
                    if let Some(f) = &on_command {
                        f(command, cx);
                    }
                });
                return;
            }
            let on_choose = move |command: &str, cx: &mut WindowCx| match command.parse::<usize>() {
                Ok(i) => {
                    if let Some(f) = &on_change
                        && (i != selected || notify_reselect)
                    {
                        f(&i, cx);
                    }
                }
                Err(_) => {
                    if let Some(f) = &on_command {
                        f(command, cx);
                    }
                }
            };
            // One choice: under the field where it's asked, the current
            // choice lit; else the current one over the field.
            if below {
                let lit = (selected < options.len()).then(|| selected.to_string());
                menu::popup_hung(cx, menu, field, lit.as_deref(), None, on_choose);
            } else {
                menu::popup_over(cx, menu, field, over, on_choose);
            }
        });
        // (A disabled field has nothing to open: a command opens no more
        // than a press does.)
        if let Some(opener) = &opener {
            *opener.0.field.borrow_mut() = self.enabled.then(|| (open.clone(), Rc::downgrade(&built)));
        }
        let field = field.on_click(move |_, cx| open(cx.listener_bounds(), cx));
        let field = enable_field(field, self.enabled);
        match tip {
            Some(tip) => field.tip(tip).into_element(),
            None => field.into_element(),
        }
    }
}

/// In a dark look the field draws its own disabled face and ink. Only
/// light looks fade the raised field as a whole.
pub(super) fn enable_field(field: Control, enabled: bool) -> Control {
    let field = field.enabled(enabled);
    if !enabled && super::buttons::dims_itself() { field.unfaded() } else { field }
}

fn field_gradient(p: &olo_theme::Palette) -> [olo_theme::Rgba; 2] {
    [olo_theme::tint(p.menu_background, 0.82), p.shade(p.menu_background, 1.05)]
}

/// A pop-up field's look, filling `field`, with the drop-down
/// mark at its right in `ink`. Returns where its choice goes (left of the
/// mark). A menu field's, and a tool bar's pickers'.
pub(super) fn paint_field(g: &mut Painter, field: Bounds<Pixels>, ink: Hsla, p: &olo_theme::Palette, enabled: bool) -> Bounds<Pixels> {
    if enabled {
        let [top, bottom] = field_gradient(p);
        let inner = style::inset(g, field, 1.0);
        style::vgradient(g, inner, style::c(top), style::c(bottom));
        style::frame_rect(g, field, style::shade(p, p.panel_background, 1.55));
        style::bevel(g, inner, style::c(p.shine), style::shade(p, p.menu_background, 1.2));
    } else {
        super::buttons::disabled_face(g, field, p, p.button_face(false, false).border);
    }
    let ax = field.right() - px(11.0);
    let ay = px(f32::from(field.center().y).round());
    let mut path = PathBuilder::fill();
    path.move_to(point(ax - px(4.0), ay - px(2.0)));
    path.line_to(point(ax + px(4.0), ay - px(2.0)));
    path.line_to(point(ax, ay + px(2.5)));
    path.close();
    if let Ok(path) = path.build() {
        g.paint_path(path, ink);
    }
    Bounds::from_corners(field.origin, point(field.right() - px(15.0 + m::TIGHT), field.bottom()))
}

fn field_bounds(r: Bounds<Pixels>, label_w: f32) -> Bounds<Pixels> {
    Bounds::from_corners(point(r.left() + px(label_w), r.top()), r.bottom_right())
}

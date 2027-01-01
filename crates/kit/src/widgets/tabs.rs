//! BTabView: folder tabs over a raised panel holding what the chosen tab
//! shows, drawn as the tab strip's are (one tab look in Olo): BeOS's
//! slanted in Classic, Mac OS 9's rounded in Platinum; the others a shade
//! off the panel, the chosen one in its colour and open into it, its name
//! in bold. A click on a tab chooses it,
//! and so do Next and Previous Tab (⌃Tab and ⌃⇧Tab, ⌃Page Down and
//! ⌃Page Up) wherever the keyboard is in the window, unless what has it
//! takes them (a screen being controlled): the first tab view in the
//! window has them. Agents find each tab as a `Tab`, selected or not.
//!
//! ```ignore
//! TabView::new("tabs", vec!["Live".into(), "History".into()], chosen).on_select(cx.msg_with(|i: &usize| Msg::Tab(*i))).child(content)
//! ```
//!
//! What the chosen tab shows is its child; or every tab's page is given
//! ([`TabView::pages`]), and the panel keeps one size whichever is chosen,
//! as BTabView's one frame for all its tabs did.

use std::rc::Rc;

use olo_interface::{
    Bounds, Element, FontWeight, InteractiveElement as _, IntoElement, MouseButton, Painter, ParentElement, Pixels, SharedString, Styled as _, WindowCx, agent, canvas, div, point, px,
};
use olo_kit_base::metrics as m;
use smallvec::SmallVec;

use super::{
    Light,
    strip::{self, Folder, Shape},
};
use crate::{style, theme};

/// The tabs' row.
pub const TAB_HEIGHT: f32 = 22.0;
/// How far in from the panel's left the first tab is.
const FIRST: f32 = 8.0;
/// The gap before a tab's status mark (`TabView::lights`), and the mark:
/// the status light itself, as a line of status shows it ([`LIGHT`]
/// across: the waiting light a ring, a failure a red square). (A failure
/// was a 10-point red disc with a `!`, a waiting tab a 6-point dot, and
/// neither the size of the lights beside them: Opus's and Neon's looks,
/// 2026-11-28. A failure and waiting still differ by shape, ring and
/// square.)
const TAB_DOT_GAP: f32 = m::MARK_GAP;
const TAB_DOT: f32 = super::LIGHT;
fn tab_badge_width(badge: Option<&(SharedString, olo_theme::Rgba)>) -> f32 {
    badge.map_or(0.0, |(text, _)| TAB_DOT_GAP + style::count_width(text))
}

fn tab_mark_width(light: Option<Light>, badge: Option<&(SharedString, olo_theme::Rgba)>) -> f32 {
    if badge.is_some() {
        tab_badge_width(badge)
    } else if light.is_some() {
        TAB_DOT_GAP + TAB_DOT
    } else {
        0.0
    }
}

/// The room a tab keeps beside its name for a status mark: its own mark's,
/// or, where every tab keeps room for one (`TabView::light_room`), the
/// widest mark's whether it has one or not.
fn mark_room(light: Option<Light>, badge: Option<&(SharedString, olo_theme::Rgba)>, keep: bool) -> f32 {
    let own = tab_mark_width(light, badge);
    if keep { own.max(TAB_DOT_GAP + TAB_DOT) } else { own }
}

type SelectFn = Rc<dyn Fn(&usize, &mut WindowCx)>;

pub struct TabView {
    id: SharedString,
    tabs: Rc<[SharedString]>,
    lights: Rc<[Option<Light>]>,
    badges: Rc<[Option<(SharedString, olo_theme::Rgba)>]>,
    /// What each badge counts, in words (`badge_tips`).
    badge_tips: Rc<[Option<SharedString>]>,
    selected: usize,
    on_select: Option<SelectFn>,
    children: SmallVec<[Element; 2]>,
    grows: bool,
    /// Its children are every tab's page (`pages`).
    paged: bool,
    /// The pages that fill the panel to its frame (`fill_page`).
    fill: SmallVec<[usize; 2]>,
    /// Its tabs can be chosen (`enabled`).
    enabled: bool,
    /// Every tab keeps room for a status mark (`light_room`).
    light_room: bool,
    fit_names: bool,
}

impl TabView {
    pub fn new(id: impl Into<SharedString>, tabs: impl Into<Rc<[SharedString]>>, selected: usize) -> TabView {
        TabView {
            id: id.into(),
            tabs: crate::words::of_all(tabs.into()),
            lights: Rc::from([]),
            badges: Rc::from([]),
            badge_tips: Rc::from([]),
            selected,
            on_select: None,
            children: SmallVec::new(),
            grows: false,
            paged: false,
            fill: SmallVec::new(),
            enabled: true,
            light_room: false,
            fit_names: false,
        }
    }

    /// How wide it must be to show each tab's name whole beside its mark
    /// (its light, its badge's count), each in bold as when chosen, at
    /// every scale it snaps to (1×, 1.25×, 1.5×, 1.75×, 2×), in whole
    /// points: what an app chooses its tabs' form by where they may not
    /// fit, never a guess (Agent Armada's long names, short names or its
    /// pop-up: with badges, at 1.5× in a vertical third, a guess of 500
    /// points cut "Provi…" and "Activ…", found-3). [`tabs_width`] for
    /// one with no marks. Kept, as asked again every frame, by everything
    /// it depends on ([`whole_key`]): a count grown, a language or look
    /// changed, is measured anew at once.
    pub fn whole_width(&self) -> f32 {
        let key = whole_key(&self.tabs, &self.lights, &self.badges, self.light_room);
        if let Some(width) = WHOLE.with(|w| w.borrow().get(&key).copied()) {
            return width;
        }
        let width = whole_width_of(&self.tabs, &self.lights, &self.badges, self.light_room);
        WHOLE.with(|w| {
            let mut kept = w.borrow_mut();
            // (A few forms a window; counts come and go: never more than a page of them.)
            if kept.len() >= 64 {
                kept.clear();
            }
            kept.insert(key, width);
        });
        width
    }

    /// Allow the widest names to end in an ellipsis when the view has
    /// less than [`Self::whole_width`] even with all available space.
    /// The tip and the agent tree keep the whole name. By default the
    /// layout review reports any shortened tab name.
    pub fn fit_names(mut self) -> Self {
        self.fit_names = true;
        self
    }

    /// Its tabs can't be chosen now (with nothing to show: Calendar with
    /// no calendars, OS Updates with nothing read): their names greyed,
    /// clicks and the tab keys passing them by, read by agents as not
    /// enabled. What the chosen tab shows is as the app says. ("Search
    /// and the view popup stay live with nothing to search or show":
    /// Opus 5.5's look at Calendar's empty state, 2026-11-28.)
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    /// Every tab keeps room beside its name for a status mark
    /// ([`TabView::lights`]) whether it has one now or not, its name where
    /// it stands with one: a mark coming or going changes no tab's width
    /// and moves no name ("Reserve the space for it so the tab width
    /// doesn't change": Opus 5.5's look at Rex's Host window,
    /// 2026-11-24). For tabs whose marks come and go as things happen.
    pub fn light_room(mut self) -> Self {
        self.light_room = true;
        self
    }

    /// Optional status dot placed 6 pt after each tab's label (e.g. amber for
    /// available updates, red for a failure on that tab): the waiting
    /// light a ring, as the kit's lights draw it (`Light`). Where they come
    /// and go, keep their room ([`TabView::light_room`]).
    pub fn lights(mut self, lights: impl Into<Rc<[Option<Light>]>>) -> Self {
        self.lights = lights.into();
        self
    }

    /// Optional compact numeric/status badge placed 6 pt after each tab's label
    /// (e.g. a small amber count `"1"` for tabs that need the person's attention).
    pub fn badges(mut self, badges: impl Into<Rc<[Option<(SharedString, olo_theme::Rgba)>]>>) -> Self {
        self.badges = badges.into();
        self
    }

    /// What each tab's badge counts, in words ("1 program can't sign in"):
    /// its tip where the pointer rests on the tab, and what agents read of
    /// the tab (its value). A count is never left unexplained.
    pub fn badge_tips(mut self, tips: impl Into<Rc<[Option<SharedString>]>>) -> Self {
        self.badge_tips = tips.into();
        self
    }

    /// Every tab's page, the `i`th tab's `pages[i]`, in place of what the
    /// chosen one shows alone: all laid out in one place, one over
    /// another, the chosen one shown and the others hidden (never drawn,
    /// nor reached by the pointer, the keyboard or agents). So the panel
    /// is as tall as the tallest page, and a window that follows what it
    /// shows ([`TabView::grows`]) keeps its height, and its foot its
    /// place, as tabs are chosen (Rex's Host window's foot moved by 290
    /// points from tab to tab: both looks, 2026-11-24). A page with a
    /// list that may run long fills the room the others make
    /// ([`TabView::fill_page`]), and its list scrolls there.
    pub fn pages(mut self, pages: impl IntoIterator<Item = Element>) -> Self {
        self.children.extend(pages);
        self.paged = true;
        self
    }

    /// The `i`th of [`TabView::pages`] fills the panel to its frame rather
    /// than setting its height: a list that may run long (Rex's Host
    /// window's folders kept in step) scrolls there, in a borderless
    /// [`ScrollView`](super::ScrollView) whose bar sits against the frame
    /// and whose content the frame cuts, as a BScrollView in a tab does
    /// (cut short in mid-air, a row's last line read as a fault: both
    /// looks, 2026-11-24); the panel keeps the height the other pages give
    /// it. What the page holds is set in by [`fill_reach`] more than the
    /// other pages' content is, to line up with theirs. While it's chosen,
    /// what's in the panel must fit inside its frame, not its inset (the
    /// layout review's pane).
    /// (More than one page may: asked for each. Rex's Host window's
    /// Tweaks page is an alert of its own while a change is asked, its
    /// stripe down the panel's own edge.)
    pub fn fill_page(mut self, i: usize) -> Self {
        if !self.fill.contains(&i) {
            self.fill.push(i);
        }
        self
    }

    /// As tall as what the chosen tab shows needs, at least (else it is as
    /// tall as it's given, and what it shows fits in that): for a window
    /// that grows to what it shows (Preferences' panels). Lists in it
    /// still shrink to the room there is.
    pub fn grows(mut self) -> Self {
        self.grows = true;
        self
    }

    /// A tab is chosen (clicked, or the tab keys): its index.
    pub fn on_select(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.on_select = Some(Rc::new(f));
        self
    }
}

/// How far a [`TabView::fill_page`] reaches past the panel's inset, each
/// side: to the inside of its frame. What such a page holds is set in by
/// this and the other pages' own inset, so it lines up with theirs.
pub fn fill_reach() -> f32 {
    m::WINDOW_INSET - frame_points(olo_interface::scale_factor())
}

/// The panel's frame (its outline and bevel, on device pixels, as
/// [`paint_face`] draws them, `strip::lines`), in points at `scale`.
fn frame_points(scale: f32) -> f32 {
    (scale.floor().max(1.0) + scale.round().max(1.0)) / scale
}

/// A [`TabView::fill_page`]: the panel to its frame, taking no part in
/// its height.
fn fill(page: Element) -> Element {
    let out = px(-fill_reach());
    div().absolute().left(out).right(out).top(out).bottom(out).flex().flex_col().child(page).into_element()
}

impl ParentElement for TabView {
    fn extend(&mut self, elements: impl IntoIterator<Item = Element>) {
        self.children.extend(elements);
    }
}

/// How wide a tab view must be to show each of `tabs` whole (each with
/// the least room either side), in the language they're shown in: for a
/// window with many tabs, which is at least that wide (Preferences ▸
/// Network's eight cut "Service Order" short in English, and two names
/// in German, Spanish and French).
pub fn tabs_width(tabs: &[&str]) -> f32 {
    let shown: Vec<SharedString> = tabs.iter().map(|t| crate::words::of_text(t)).collect();
    whole_width_of(&shown, &[], &[], false)
}

/// How wide a tab view of `tabs` (as shown, in the language) must be to
/// show each name whole beside its mark (`lights`, `badges`, the room
/// kept for one: `keep`), in whole points: [`tabs_width`]'s measure,
/// and [`TabView::whole_width`]'s.
fn whole_width_of(tabs: &[SharedString], lights: &[Option<Light>], badges: &[Option<(SharedString, olo_theme::Rgba)>], keep: bool) -> f32 {
    // (A name drawn at a device scale can come out a point or two wider
    // than measured unscaled: German's "Dienstreihenfolge" did.)
    const HINTING: f32 = 2.0;
    let least = Shape::now().name_pads().1;
    let bold = style::ui_font(FontWeight::BOLD);
    let names: Vec<f32> = tabs.iter().map(|t| f32::from(style::text_width(t.clone(), style::PLAIN_SIZE, bold.clone()))).collect();
    let marks: Vec<f32> = (0..tabs.len()).map(|i| mark_room(lights.get(i).copied().flatten(), badges.get(i).and_then(|b| b.as_ref()), keep)).collect();
    // (By `places` itself, at each scale it snaps to: each name whole in
    // its tab beside its mark, as the tab view draws it, chosen and so
    // in bold.)
    let whole = |w: f32| {
        let outer = Bounds { origin: point(px(0.0), px(0.0)), size: olo_interface::size(px(w), px(TAB_HEIGHT)) };
        [1.0, 1.25, 1.5, 1.75, 2.0].iter().all(|&s| places(s, outer, tabs, lights, badges, keep).iter().zip(names.iter().zip(&marks)).all(|(r, (n, mark))| f32::from(r.size.width) - 2.0 * least - mark >= *n + HINTING))
    };
    let sum: f32 = names.iter().sum::<f32>() + marks.iter().sum::<f32>();
    let (mut lo, mut hi) = (sum, sum + 64.0 * names.len().max(1) as f32 + 2.0 * FIRST);
    while hi - lo > 0.25 {
        let mid = (lo + hi) / 2.0;
        if whole(mid) { hi = mid } else { lo = mid }
    }
    hi.ceil()
}

thread_local! {
    /// [`TabView::whole_width`]'s answers, by all they depend on ([`whole_key`]).
    static WHOLE: std::cell::RefCell<std::collections::HashMap<String, f32>> = Default::default();
}

/// What a tab view's whole width depends on, in one key: the language,
/// the look's tabs (platinum's are rounded, with other room), the room
/// kept for a mark, and each tab's name as shown and its mark (a
/// badge's text, or a light). Sizes are the kit's own points, set by
/// no setting.
fn whole_key(tabs: &[SharedString], lights: &[Option<Light>], badges: &[Option<(SharedString, olo_theme::Rgba)>], keep: bool) -> String {
    let mut key = format!("{}\u{1}{}\u{1}{keep}", crate::words::current().code, theme::palette().theme);
    for (i, name) in tabs.iter().enumerate() {
        let mark = match (badges.get(i).and_then(|b| b.as_ref()), lights.get(i).copied().flatten()) {
            (Some((text, _)), _) => text.to_string(),
            (None, Some(_)) => "\u{2}".to_owned(),
            (None, None) => String::new(),
        };
        key.push_str(&format!("\u{1}{name}\u{3}{mark}"));
    }
    key
}

/// Each tab's place along the top of `outer`, the first [`FIRST`] in
/// and the look's gap between: as wide as its name in bold and its room
/// either side; where they don't all fit, with less room (to the least),
/// then the widest cut back, their names cut short
/// ([`strip::fit_widths`]).
fn places(scale: f32, outer: Bounds<Pixels>, tabs: &[SharedString], lights: &[Option<Light>], badges: &[Option<(SharedString, olo_theme::Rgba)>], keep: bool) -> Vec<Bounds<Pixels>> {
    let sh = Shape::now();
    let (pad, least) = sh.name_pads();
    let bold = style::ui_font(FontWeight::BOLD);
    let names: Vec<f32> = tabs
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let dot = mark_room(lights.get(i).copied().flatten(), badges.get(i).and_then(|b| b.as_ref()), keep);
            f32::from(style::text_width(t.clone(), style::PLAIN_SIZE, bold.clone())) + dot
        })
        .collect();
    let n = names.len().max(1) as f32;
    let room = f32::from(outer.size.width) - 2.0 * FIRST - sh.gap * (n - 1.0);
    // Reserve 2pt-grid ceil headroom (`2.0 * n`) when distributing extra pad above
    // `least` so `fit_widths` never caps the widest tab while shorter tabs still
    // carry spare padding on tight tab strips.
    let pad = ((room - names.iter().sum::<f32>() - 2.0 * n) / (2.0 * n)).clamp(least, pad);
    let natural: Vec<f32> = names.iter().map(|w| w + 2.0 * pad).collect();
    let widths = strip::fit_widths(&natural, room, 2.0 * least + 24.0);
    let snap = |v: f32| px((v * scale).round() / scale);
    let (mut x, top) = (f32::from(outer.left()) + FIRST, f32::from(outer.top()));
    widths
        .iter()
        .map(|&w| {
            let r = Bounds::from_corners(point(snap(x), snap(top)), point(snap(x + w), snap(top + TAB_HEIGHT)));
            x += w + sh.gap;
            r
        })
        .collect()
}

impl IntoElement for TabView {
    fn into_element(self) -> Element {
        let TabView { id, tabs, lights, badges, badge_tips, selected, on_select, children, grows, paged, fill: fills, enabled, light_room, fit_names } = self;
        let filled = paged && fills.contains(&selected);
        // (Every page in one grid cell, as tall as the tallest: the one
        // chosen shown.)
        let children: SmallVec<[Element; 2]> = if paged {
            let pages = children.into_iter().enumerate().map(|(i, page)| {
                let page = if fills.contains(&i) { fill(page) } else { page };
                let at = div().row_start(1).col_start(1).min_w_0().flex().flex_col().child(page);
                if i == selected { at } else { at.invisible() }
            });
            smallvec::smallvec![div().relative().w_full().flex_1().grid().grid_cols(1).children(pages).into_element()]
        } else {
            children
        };
        let n = tabs.len();
        let (painted, pressed) = (tabs.clone(), tabs.clone());
        let (painted_lights, pressed_lights) = (lights.clone(), lights.clone());
        let (painted_badges, pressed_badges) = (badges.clone(), badges.clone());
        let (clicked, keys) = (on_select.clone(), on_select);
        let painted_tips = badge_tips.clone();
        let face = canvas(move |g, outer| paint_face(g, outer, &painted, &painted_lights, &painted_badges, &painted_tips, selected, filled, enabled, light_room, fit_names))
            .paint_key(style::key((&*tabs, &*lights, &*badges, &*badge_tips, selected, filled, enabled, light_room, fit_names)))
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, move |e, cx| {
                let at = places(cx.scale_factor(), cx.listener_bounds(), &pressed, &pressed_lights, &pressed_badges, light_room);
                let hit = at.iter().position(|r| r.contains(&e.position));
                if let (Some(i), Some(f)) = (hit, &clicked)
                    && i != selected
                    && enabled
                {
                    f(&i, cx);
                }
            })
            // The window's tab keys, unless a tab view before this one in
            // the window has them.
            .on_window_key_down(move |e, cx| {
                let step = crate::tab_step(&e.keystroke);
                if step != 0
                    && n > 1
                    && enabled
                    && let Some(f) = &keys
                {
                    f(&((selected as i32 + step).rem_euclid(n as i32) as usize), cx);
                    cx.stop_propagation();
                }
            });
        let _ = id;
        if grows {
            // (In the flow, so it is as tall as what's in it.)
            return div()
                .relative()
                .w_full()
                .min_h_full()
                .flex()
                .flex_col()
                .child(face)
                .child(div().flex_1().flex().flex_col().mt(px(TAB_HEIGHT + m::WINDOW_INSET)).mx(px(m::WINDOW_INSET)).mb(px(m::WINDOW_INSET)).children(children));
        }
        div()
            .relative()
            .size_full()
            .child(face)
            // Inside the panel, from under the tabs (its top line is under
            // them), so what's in it is on the two-point grid.
            .child(div().absolute().left(px(m::WINDOW_INSET)).top(px(TAB_HEIGHT + m::WINDOW_INSET)).right(px(m::WINDOW_INSET)).bottom(px(m::WINDOW_INSET)).flex().flex_col().children(children))
    }
}

/// The tabs and the panel under them, as a tab strip's folder tabs
/// ([`strip`](super::strip)'s, Ben's "folder tabs" look): the others a
/// shade off the panel and behind its edge, the chosen one in the
/// panel's colour and open into it; the panel outlined, lit along its
/// top and left and shaded along its bottom and right.
#[allow(clippy::too_many_arguments)]
fn paint_face(
    g: &mut Painter,
    outer: Bounds<Pixels>,
    tabs: &[SharedString],
    lights: &[Option<Light>],
    badges: &[Option<(SharedString, olo_theme::Rgba)>],
    badge_tips: &[Option<SharedString>],
    selected: usize,
    filled: bool,
    enabled: bool,
    keep: bool,
    fit_names: bool,
) {
    let p = theme::palette();
    let sh = Shape::now();
    let least = sh.name_pads().1;
    let mut f = Folder::of(Some((style::c(p.panel_background), style::c(p.panel_text))));
    // (Raised, its light must read at night too: a strip's chosen tab is
    // lit 8% toward white there, the panel 17%; Astra, 2026-11-14.)
    let mut lit = if p.mode == olo_theme::ThemeMode::Dark { style::c(olo_theme::mix(p.panel_background, olo_theme::WHITE, 0.17)) } else { f.front_light };
    // Turned off: its frame's lines half way to the panel, as a control
    // that can't be used is faded, so the panel reads as off with its
    // greyed names (its names grey over a frame at full strength read as
    // a fault: Opus's look, 2026-11-29). What its page shows is its app's.
    if !enabled {
        let ground = olo_interface::Rgba::from(style::c(p.panel_background));
        let dim = |c: olo_interface::Hsla| -> olo_interface::Hsla {
            let a = olo_interface::Rgba::from(c);
            let k = super::control::DISABLED_OPACITY;
            olo_interface::Rgba { r: ground.r + (a.r - ground.r) * k, g: ground.g + (a.g - ground.g) * k, b: ground.b + (a.b - ground.b) * k, a: 1.0 }.into()
        };
        (f.outline, f.front_shadow, f.shadow, f.soft, f.light) = (dim(f.outline), dim(f.front_shadow), dim(f.shadow), dim(f.soft), dim(f.light));
        lit = dim(lit);
    }
    let s = g.scale_factor();
    let (hair, bev) = strip::lines(g);
    let at = |v: f32| px(v / s);
    let rect = |g: &mut Painter, (l, t, r, b): (f32, f32, f32, f32), c| {
        if r > l && b > t {
            style::fill_rect(g, Bounds::from_corners(point(at(l), at(t)), point(at(r), at(b))), c);
        }
    };
    let rects = places(s, outer, tabs, lights, badges, keep);
    // (The panel's edge: its outline's row, on a device pixel.)
    let y0 = strip::dev(g, outer.top() + px(TAB_HEIGHT));
    let (l, rr, b) = (strip::dev(g, outer.left()), strip::dev(g, outer.right()), strip::dev(g, outer.bottom()));
    // (A tab's foot: a folder over it ends at `y`.)
    let foot = |r: &Bounds<Pixels>, y: f32| Bounds::from_corners(r.origin, point(r.right(), at(y)));
    // (The tabs not chosen, behind the chosen one: a shade darker than the
    // panel in a dark look, as they are in a light one. A strip's folder
    // tabs are a shade lighter there, under a chosen tab in the content's
    // dark colours; over the panel's own, here, lighter read as in front
    // of the chosen one: the Kernel tab's reviews, 2026-11-20.)
    // (A third of the way to black in dark mode so unselected tabs recede
    // clearly behind the selected tab's panel fill.)
    let behind = if p.mode == olo_theme::ThemeMode::Dark { style::c(olo_theme::mix(p.panel_background, olo_theme::BLACK, 0.34)) } else { f.behind };
    for (_, r) in rects.iter().enumerate().filter(|&(i, _)| i != selected) {
        strip::folder(g, foot(r, y0 + hair), behind, f.light, f.shadow, f.soft, sh);
    }
    rect(g, (l, y0, rr, b), f.outline);
    rect(g, (l + hair, y0 + hair, rr - hair, b - hair), f.front_shadow);
    rect(g, (l + hair, y0 + hair, rr - hair - bev, b - hair - bev), lit);
    rect(g, (l + hair + bev, y0 + hair + bev, rr - hair - bev, b - hair - bev), f.front);
    if let Some(r) = rects.get(selected) {
        strip::folder(g, foot(r, y0 + hair + bev), f.front, lit, f.front_shadow, f.outline, sh);
        // The panel's light runs into the tab's, either side.
        let (tl, tr) = (strip::dev(g, r.left()), strip::dev(g, r.right()));
        rect(g, (l + hair, y0 + hair, tl + hair, y0 + hair + bev), lit);
        rect(g, (tr - hair, y0 + hair, rr - hair - bev, y0 + hair + bev), lit);
    }
    // (What's in it must fit inside its inset.)
    // (A page that fills the panel, its frame: `TabView::fill_page`.)
    let inset = if filled { frame_points(s) } else { m::WINDOW_INSET };
    crate::review::pane(g, Bounds::from_corners(point(outer.left() + px(inset), outer.top() + px(TAB_HEIGHT)), point(outer.right() - px(inset), outer.bottom() - px(inset))));
    // (The tabs go where their names' lengths put them: lined up with
    // what's under them only by chance.)
    crate::review::own_grid(g, Bounds::from_corners(outer.origin, point(outer.right(), outer.top() + px(TAB_HEIGHT))));
    // Every name centred in its tab's face, the chosen one's in bold.
    let cy = (outer.top() + at(hair + bev) + at(y0)) / 2.0;
    for (i, r) in rects.iter().enumerate() {
        let on = i == selected;
        let label = tabs.get(i).cloned().unwrap_or_default();
        let dot = lights.get(i).copied().flatten();
        let badge = badges.get(i).and_then(|b| b.as_ref());
        let dot_extra = mark_room(dot, badge, keep);
        let (font, ink) = if on { (style::ui_font(FontWeight::BOLD), f.front_ink) } else { (style::ui_font(FontWeight::NORMAL), f.ink) };
        // (Not to be chosen now: every name greyed, the chosen one's too.)
        let ink = if enabled { ink } else { style::disabled_text(&p) };
        let room = r.size.width - px(2.0 * least + dot_extra);
        let text_w = style::text_width(label.clone(), style::PLAIN_SIZE, font.clone());
        // (A page's name cut short hides what the page is for: the
        // review hears of it. French's Network tabs were "Ordre des se…"
        // and "Mise en form…", and a label cut with "…" fits.)
        if !fit_names && crate::review::recording(g) && text_w > room {
            crate::review::cut_name(g, *r, &label);
        }
        // (A tab with no mark has its name in the middle, its room kept
        // where every tab keeps room for one: General stood to the left of
        // the middle of its tab for a mark it hadn't: Neon's look,
        // 2026-11-29.)
        if let Some((b_text, b_fill)) = badge {
            let shown_w = text_w.min(room);
            let total_w = shown_w + px(dot_extra);
            let left_x = r.center().x - total_w / 2.0;
            style::label_fit(g, left_x, cy, style::Align::Left, label.clone(), style::PLAIN_SIZE, font, ink, room);
            // (Its disc's middle on the middle of the name's capitals, as drawn.)
            let caps = style::baseline_at(g, cy, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0);
            style::count(g, left_x + shown_w + px(TAB_DOT_GAP), caps, b_text, style::c(*b_fill), style::ink_on(*b_fill), (r.top(), r.bottom()));
        } else if dot.is_some() {
            let shown_w = text_w.min(room);
            let total_w = shown_w + px(dot_extra);
            // 1 pt optical nudge left so a lighter trailing badge balances the leading capital.
            let left_x = r.center().x - total_w / 2.0 - px(1.0);
            style::label_fit(g, left_x, cy, style::Align::Left, label.clone(), style::PLAIN_SIZE, font, ink, room);
            let cap_mid = style::baseline_at(g, cy, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0);
            if let Some(light) = dot {
                let dot_cx = left_x + shown_w + px(TAB_DOT_GAP + TAB_DOT / 2.0);
                super::paint_light(g, point(dot_cx, cap_mid), TAB_DOT, light);
            }
        } else {
            style::label_fit(g, r.center().x, cy, style::Align::Center, label.clone(), style::PLAIN_SIZE, font, ink, room);
        }
        // (What its badge counts: its tip on the tab, and its value to agents.)
        let tip = badge.and(badge_tips.get(i).cloned().flatten());
        if let Some(tip) = &tip {
            crate::cut::note(g, tip.clone(), *r);
        }
        g.agent(agent::Node {
            role: "Tab",
            name: Some(label),
            value: tip.or_else(|| badge.map(|(count, _)| count.clone())),
            bounds: *r,
            enabled,
            clickable: enabled,
            selected: Some(on),
            ..Default::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_return_stay_on_the_visible_tab_while_a_switch_is_pending() {
        use crate::{lint, widgets::Button};
        use olo_interface::{Cx, FocusHandle, TextInputEvent, View};
        use std::sync::mpsc;

        struct Pages {
            shown: usize,
            fields: [FocusHandle; 2],
            heard: mpsc::Sender<(usize, &'static str)>,
        }

        impl View for Pages {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let pages = self.fields.iter().enumerate().map(|(i, field)| {
                    let [key, text, click] = std::array::from_fn(|_| self.heard.clone());
                    let input = div()
                        .h(px(24.0))
                        .track_focus(field)
                        .on_key_down(move |e, _| {
                            if e.keystroke.key == "down" {
                                key.send((i, "down")).unwrap();
                            }
                        })
                        .on_text_input(move |_, _| text.send((i, "text")).unwrap());
                    div().flex().flex_col().child(input).child(Button::new("Apply").default(true).on_click(move |_, _| click.send((i, "apply")).unwrap()))
                });
                // Agent Settings requests the list's focus before Rex
                // replies with the page to display.
                let fields = self.fields.clone();
                TabView::new("pages", vec!["Changes".into(), "Remembered".into()], self.shown).pages(pages).on_select(move |&i, cx| fields[i].focus(cx)).into_element()
            }
        }

        let _lint = lint::Lint::new();
        let (heard, events) = mpsc::channel();
        let window = crate::open_window(crate::WindowOptions::new("Agent Settings", 320.0, 180.0), move |cx| {
            let fields = [FocusHandle::new(), FocusHandle::new()];
            fields[0].focus(cx);
            Pages { shown: 0, fields, heard }
        });
        let press = |key: &'static str| lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let input = || {
            press("down");
            press("enter");
            lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("x".into())));
            events.try_iter().collect::<Vec<_>>()
        };
        let show = |page| {
            window.update(move |view, cx| {
                view.shown = page;
                cx.invalidate();
            });
        };
        press("ctrl-tab");
        assert_eq!(input(), [(0, "down"), (0, "apply"), (0, "text")]);
        show(1);
        assert_eq!(input(), [(1, "down"), (1, "apply"), (1, "text")]);
        show(0);
        assert_eq!(input(), [(0, "apply")], "the hidden field still took input");
        window.close();
    }

    #[test]
    fn fitting_a_tab_name_allows_an_ellipsis_but_still_reports_a_clip() {
        use olo_interface::{Cx, View};
        const NAME: &str = "Storefront passwords";
        struct Tabs {
            fit: bool,
            clip: bool,
        }
        impl View for Tabs {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let tabs = TabView::new("tabs", vec![NAME.into()], 0);
                let tabs = if self.fit { tabs.fit_names() } else { tabs };
                // The wider view draws the whole name behind the edge of its parent.
                div().w(px(100.0)).h_full().overflow_hidden().child(div().w(px(if self.clip { 240.0 } else { 100.0 })).h_full().child(tabs)).into_element()
            }
        }

        let _lint = crate::lint::Lint::new();
        for (fit, clip) in [(false, false), (true, false), (true, true)] {
            let window = crate::open_window(crate::WindowOptions::new("Tabs", 300.0, 120.0), move |_| Tabs { fit, clip });
            let found = crate::lint::on(&window, |cx| crate::review::review_window(cx, false).0.findings).unwrap();
            let cut = found.iter().any(|f| f.kind == "text-cut" && f.text.contains(NAME));
            assert_eq!(cut, !fit || clip, "fit {fit}, clip {clip}, {found:?}");
            if fit && !clip {
                let (lines, tips) = crate::lint::on(&window, |cx| (crate::review::drawn_lines(cx), cx.cut_texts())).unwrap();
                assert!(lines.iter().any(|(s, _, _)| s.starts_with("Store") && s.ends_with('…')), "{lines:?}");
                assert!(tips.iter().any(|(_, s)| s.as_ref() == NAME), "{tips:?}");
                assert!(crate::lint::nodes(&window).iter().any(|n| n.role == "Tab" && n.name.as_deref() == Some(NAME)));
            }
            window.close();
        }
    }

    /// Each tab's place, as `places` gives it at `scale` in a tab view `width` wide: "x+w"
    /// a tab, to a hundredth.
    fn drawn(names: &[&str], width: f32, scale: f32, badges: &[Option<(SharedString, olo_theme::Rgba)>]) -> String {
        let shown: Vec<SharedString> = names.iter().map(|t| crate::words::of_text(t)).collect();
        let outer = Bounds { origin: point(px(0.0), px(0.0)), size: olo_interface::size(px(width), px(TAB_HEIGHT)) };
        places(scale, outer, &shown, &[], badges, false).iter().map(|r| format!("{:.2}+{:.2}", f32::from(r.origin.x), f32::from(r.size.width))).collect::<Vec<_>>().join(" ")
    }

    /// Every app's tab bar but Armada's draws as it did before a tab's marks were measured
    /// with it (found-3): `tabs_width`'s answer, and each tab's place in a tab view that wide
    /// at each of the five scales, for Preferences ▸ Network's eight names and the Pool's
    /// three, pinned from the code before.
    #[test]
    fn tabs_width_and_each_tabs_place_are_as_they_were() {
        let pinned: [(&[&str], &str); 2] = [(&["Wi-Fi", "Ethernet", "VPN", "Service Order", "DNS", "Hosts", "Shaping", "Details"], "589\n1: 8.00+56.00 66.00+80.00 148.00+52.00 202.00+108.00 312.00+52.00 366.00+60.00 428.00+76.00 506.00+68.00\n1.25: 8.00+56.00 66.40+80.00 148.00+52.00 202.40+108.00 312.00+52.00 366.40+60.00 428.00+76.00 506.40+68.00\n1.5: 8.00+56.00 66.00+80.00 148.00+52.00 202.00+108.00 312.00+52.00 366.00+60.00 428.00+76.00 506.00+68.00\n1.75: 8.00+56.00 66.29+80.00 148.00+52.00 202.29+108.00 312.00+52.00 366.29+60.00 428.00+76.00 506.29+68.00\n2: 8.00+56.00 66.00+80.00 148.00+52.00 202.00+108.00 312.00+52.00 366.00+60.00 428.00+76.00 506.00+68.00"), (&["Accounts", "Activity", "Service"], "246\n1: 8.00+82.00 92.00+72.00 166.00+70.00\n1.25: 8.00+82.40 92.00+72.00 166.40+69.60\n1.5: 8.00+82.00 92.00+72.00 166.00+70.00\n1.75: 8.00+82.29 92.00+72.00 166.29+69.71\n2: 8.00+82.00 92.00+72.00 166.00+70.00")];
        for (names, was) in pinned {
            let width = tabs_width(names);
            let got = std::iter::once(format!("{width}")).chain([1.0, 1.25, 1.5, 1.75, 2.0].map(|s| format!("{s}: {}", drawn(names, width, s, &[])))).collect::<Vec<_>>().join("\n");
            assert_eq!(got, was, "{names:?}");
        }
    }

    /// A count is the same disc wherever the kit draws one: on a tab, in a menu field and
    /// in a segment. At each of the five scales it is as tall in all three, a circle for
    /// one figure, with as many device pixels over its figures as under them. Across,
    /// the figures start on a device pixel, as every label does, the one that puts their
    /// ink nearest the disc's middle. (Three sizes were drawn, 13, 14 and 15 points, each
    /// rounded apart from its figures: a tab's count had 5 pixels over it and 6 under
    /// at 1.75×, and a "1" stood a pixel and a half left of its disc's middle at 2×.)
    #[test]
    fn a_count_is_one_disc_with_its_figures_in_the_middle() {
        use olo_interface::{Cx, Element, IntoElement as _, ParentElement as _, Styled as _, View, div};
        struct Counts;
        impl View for Counts {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let amber: olo_theme::Rgba = [0xE3, 0xA0, 0x08, 0xFF];
                let count = |n: &str| Some((SharedString::from(n.to_owned()), amber));
                let tabs = TabView::new("t", ["Status", "Providers", "Activity", "Vault"].map(SharedString::from).to_vec(), 0)
                    .badges(vec![count("1"), count("18"), count("108"), count("99+")])
                    .child(crate::widgets::MenuField::new("project", vec!["Amber".into()], 0).mark("8", amber, "Blue needs you"));
                let segments = crate::widgets::SegmentedControl::new("s", [crate::widgets::Segment::new("Calls").count(7), crate::widgets::Segment::new("Messages").count(42)], 0);
                div().size_full().flex().flex_col().child(div().h(px(120.0)).child(tabs)).child(segments).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Counts", 640.0, 200.0), |_| Counts);
        let mut faults = Vec::new();
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while crate::lint::on(&window, move |cx| {
                cx.set_headless_scale(scale);
                cx.scale_factor() == scale
            }) != Some(true)
            {
                assert!(std::time::Instant::now() < until, "{scale}×: never taken");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let parts = crate::lint::on(&window, crate::review::drawn_parts).expect("the window draws");
            let text = |label: &str| parts.texts.iter().find(|t| t.label == label).unwrap_or_else(|| panic!("{scale}×: “{label}” isn't drawn"));
            let nodes = crate::lint::nodes(&window);
            let mut tall = Vec::new();
            for (figures, name) in [("1", "Status"), ("18", "Providers"), ("108", "Activity"), ("99+", "Vault"), ("8", "Amber"), ("7", "Calls"), ("42", "Messages")] {
                let said = match name {
                    "Amber" => Some(("Status", "Blue needs you")),
                    "Calls" | "Messages" => None,
                    tab => Some(("Tab", tab)),
                };
                if let Some((role, label)) = said {
                    assert!(nodes.iter().any(|n| n.role == role && n.name.as_deref() == Some(label) && n.value.as_deref() == Some(figures)), "{scale}× {label} {figures}");
                }
                let (figures_at, name_at) = (text(figures), text(name));
                let inside = olo_kit_base::layout_review::Pos2 { x: figures_at.rect.center().x, y: figures_at.middle };
                let disc =
                    parts.fills.iter().map(|f| f.rect).filter(|r| r.contains(inside)).min_by(|a, b| a.area().total_cmp(&b.area())).unwrap_or_else(|| panic!("{scale}×: “{figures}” has no disc"));
                // (In device pixels: the disc over the figures' capitals, and under them.)
                let over = (figures_at.baseline - figures_at.size * style::CAP_HEIGHT - disc.top()) * scale;
                let under = (disc.bottom() - figures_at.baseline) * scale;
                if (over - under).abs() > 0.05 || (under - under.round()).abs() > 0.05 {
                    faults.push(format!("{scale}×: “{figures}” isn't in its disc's middle on whole pixels: {over:.2} px of it over the figures, {under:.2} under"));
                }
                let off = (disc.center().y - name_at.middle) * scale;
                if off.abs() > 1.0 {
                    faults.push(format!("{scale}×: “{figures}”'s disc is {off:.2} px off the middle of {name}'s capitals"));
                }
                // (Across, by the figures' ink: a lone figure's is as wide as its outline,
                // which a "1"'s advance is nearly twice. Half a pixel off the middle at
                // most, which is a pixel between the room before it and after.)
                let (before, after) = ((figures_at.rect.left() - disc.left()) * scale, (disc.right() - figures_at.rect.right()) * scale);
                if (before - after).abs() > 1.05 {
                    faults.push(format!("{scale}×: “{figures}” is off its disc's middle: {before:.2} px before it, {after:.2} after"));
                }
                if figures.len() == 1 {
                    if (disc.width() - disc.height()).abs() * scale > 0.05 {
                        faults.push(format!("{scale}×: a lone figure's disc isn't round: {} by {}", disc.width(), disc.height()));
                    }
                    let ts = olo_interface::thread_text_system();
                    let ink =
                        ts.typographic_bounds(ts.resolve_font(&style::ui_font(olo_interface::FontWeight::BOLD)), px(figures_at.size), figures.chars().next().unwrap()).expect("the figure's outline");
                    if (figures_at.rect.width() - f32::from(ink.size.width)).abs() > 0.05 {
                        faults.push(format!("{scale}×: “{figures}” is set by its advance, not its ink: {} pt wide for {} of ink", figures_at.rect.width(), f32::from(ink.size.width)));
                    }
                    // (Between two pixels a figure six pixels tall is a blur.)
                    let pen = (figures_at.rect.left() - f32::from(ink.origin.x)) * scale;
                    if (pen - pen.round()).abs() > 0.05 {
                        faults.push(format!("{scale}×: “{figures}” starts between two device pixels, at {pen:.2}"));
                    }
                }
                // (Thirteen points, to the pixel: fourteen filled a tab's twenty-point face.
                // Ben, 2026-12-10.)
                if (disc.height() * scale - 13.0 * scale).abs() > 0.8 {
                    faults.push(format!("{scale}×: “{figures}” has a {} pt disc", disc.height()));
                }
                tall.push((figures, disc.height() * scale));
            }
            if let Some(odd) = tall.iter().find(|(_, h)| (h - tall[0].1).abs() > 0.05) {
                faults.push(format!("{scale}×: “{}” has a {} px disc beside one of {} px", odd.0, odd.1, tall[0].1));
            }
            for finding in olo_kit_base::layout_review::review(&parts, 640.0, 200.0, scale) {
                if finding.kind == "cramped" {
                    faults.push(format!("{scale}×: {}", finding.text));
                }
            }
        }
        window.close();
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    /// A tab view's whole width is measured anew the moment anything it depends on changes:
    /// a count grown from 36 to 136 and back, and the language, changed as Preferences
    /// changes it while the window is open; each the same as a measure from nothing. Run
    /// again in a process of its own: the language is the whole process's. (found-3: the
    /// measure an app picks its tabs' form by.)
    #[test]
    fn whole_width_follows_a_count_and_the_language_at_once() {
        const TEST: &str = "widgets::tabs::tests::whole_width_follows_a_count_and_the_language_at_once";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_KIT_TABS_TEST_LANGUAGE", test: TEST, args: &["--exact", TEST, "--nocapture", "--test-threads", "1"] };
        if !invocation.is_child() {
            let out = invocation.prepare(&mut std::process::Command::new(std::env::current_exe().unwrap())).env_remove("OLO_LANGUAGE").output().unwrap();
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        let amber: olo_theme::Rgba = [0xE3, 0xA0, 0x08, 0xFF];
        let view = |count: &str| TabView::new("t", ["Agent", "Status", "Providers", "Activity"].map(SharedString::from).to_vec(), 0).badges(vec![None, None, Some((SharedString::from(count.to_owned()), amber)), Some((SharedString::from("4"), amber))]);
        let fresh = |v: &TabView| whole_width_of(&v.tabs, &v.lights, &v.badges, v.light_room);
        let few = view("36").whole_width();
        let more = view("136").whole_width();
        assert!(more > few, "136 ({more}) no wider than 36 ({few})");
        assert_eq!((more, view("36").whole_width()), (fresh(&view("136")), fresh(&view("36"))), "a count's measure kept for another");
        crate::words::set("de");
        let german = view("36");
        assert_ne!(german.tabs.iter().map(|t| t.to_string()).collect::<Vec<_>>(), ["Agent", "Status", "Providers", "Activity"], "the names aren't German");
        assert_eq!(german.whole_width(), fresh(&german), "English's measure kept for German's names");
        assert_ne!(german.whole_width(), few);
        crate::words::set("en");
        assert_eq!(view("36").whole_width(), few, "back in English, not English's measure");
    }
}

//! Grouped windows: windows on the screen that share one frame, stacked,
//! with their tabs side by side along its top as a tab bar (never
//! overlapping: narrowed alike when they don't all fit), and the front
//! one showing. Clicking a tab brings that window forward; moving or
//! sizing the front one takes the others along.
//!
//! An app's windows group by themselves (`Grouping::Auto`), on each
//! display (each display's workspace has its own groups), unless
//! `TilingSettings::ungrouped_apps` lists it (Tracker's and Deskbar's
//! Group Windows). By hand, as in Haiku's Stack & Tile (with ⌘ for its
//! Option key; `tabdrag`), any window can be taken out of its group
//! (`Grouping::Alone`: it stays on its own until put in one) or put in
//! any other, whatever its app (`Grouping::With`: its app's group, as a
//! guest, or one made by hand), and the tabs put in any order
//! (`WindowMeta::tab_order`). Agents do the same with `GroupWindow`,
//! `UngroupWindow` and `MoveTab`. A hand-made group left with one window,
//! or a guest whose app has no windows of its own grouping, is no more:
//! that window is on its own (`dissolve_lone`). Guests whose host's
//! windows have all left their group (taken out, put in another, closed)
//! stay together as a group of their own (`hand_down`).
//!
//! Membership isn't stored: once per loop iteration (`sync_groups`, from
//! `tick`) the groupable windows in the space are gathered by key (their
//! app's, or the group they were put in), and each group of two or more
//! is brought together. Its frame is that of its front-most window that
//! was already in the group (else, for a group just forming, of one that
//! was already on screen, else the front-most; never one just put in by
//! hand; at the size it has been asked for, if it hasn't drawn that yet,
//! and no smaller than any of its windows can be):
//! a window that opens, comes back from being hidden or arrives from
//! another workspace joins the group where it is, rather than pulling it
//! to where the new window happened to open; one that arrived keeps the
//! frame it came with, for when it is on its own again (`unpark`). It
//! doesn't lead the group, though in front, until it has drawn at the
//! group's size (`Groups::settling`): the size it opened at, or an app's
//! own resize just after (Terminal fitting its grid), isn't the
//! group's. Sizes follow only while no window's edge is being dragged,
//! so a hidden window isn't asked for a new size on every step of a
//! resize. Only the front window is drawn whole: the others
//! show just their tabs (`mark_behind`), so they don't show around it
//! while it is sized smaller. Dialogs (windows with a parent, or that
//! say they are one with xdg-dialog), fixed-size panels and fullscreen
//! windows are never grouped.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use smithay::{
    desktop::{Space, WindowSurface},
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, Size},
};

use super::{
    PointerResizeSurfaceGrab, TouchResizeSurfaceGrab, WindowElement,
    tiling::{CASCADE, least_content, least_content_of, least_framed, resizable},
};
use crate::state::{AnvilState, Backend};

/// How a window groups.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grouping {
    /// With its app's other windows (when its app's are grouped).
    #[default]
    Auto,
    /// Taken out of its group by hand: on its own until put in one.
    Alone,
    /// Put in this group by hand.
    With(GroupKey),
}

/// What a group's windows have in common.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupKey {
    /// An app's own group, with any guests put in it.
    App(String),
    /// A group made by hand.
    Id(u64),
}

static NEXT_GROUP: AtomicU64 = AtomicU64::new(1);
static NEXT_TAB: AtomicU64 = AtomicU64::new(1);

/// A number for a group, never given before (a hand-made group's id, an
/// app group's number for agents).
pub fn new_group_id() -> u64 {
    NEXT_GROUP.fetch_add(1, Ordering::Relaxed)
}

/// A tab place after every one given so far: a new window's tab goes at
/// the end of its group.
pub fn next_tab_order() -> u64 {
    NEXT_TAB.fetch_add(1, Ordering::Relaxed)
}

/// `n` tab places one after another, after every one given so far: the
/// first of them. A raise group's block (`raise_group::RaiseGroup`).
pub fn reserve_tab_orders(n: u64) -> u64 {
    NEXT_TAB.fetch_add(n, Ordering::Relaxed)
}

/// A group number and a tab place a window coming back will have
/// (`Grouping::With`, its `tab_order`), never given to another group or
/// tab meanwhile: a raise group's block of tab places
/// (`reserve_tab_orders`) made before it is put back comes after it.
pub fn reserve_restored(grouping: &Grouping, tab_order: u64) {
    if let Grouping::With(GroupKey::Id(n)) = grouping {
        NEXT_GROUP.fetch_max(n + 1, Ordering::Relaxed);
    }
    NEXT_TAB.fetch_max(tab_order + 1, Ordering::Relaxed);
}

/// A window put back as it was before a restart: groups and tab places
/// given from now on come after its.
pub fn note_restored(grouping: &Grouping, tab_order: u64) {
    if let Grouping::With(GroupKey::Id(n)) = grouping {
        NEXT_GROUP.fetch_max(n + 1, Ordering::Relaxed);
    }
    NEXT_TAB.fetch_max(tab_order + 1, Ordering::Relaxed);
}

/// Where a window last showed. An app uses the same group number
/// on every workspace of a display.
#[derive(Debug)]
struct LastSeen {
    window: WindowElement,
    display: String,
    workspace: u32,
    group: Option<u64>,
}

/// What `sync_groups` saw last time.
#[derive(Debug, Default)]
pub struct Groups {
    /// Keep a window's place while its workspace is away. A window
    /// that moves there joins the tabs that already occupied the frame.
    seen: Vec<LastSeen>,
    /// The groups on screen, each with its number (for agents) and its
    /// windows back to front.
    list: Vec<(u64, Vec<WindowElement>)>,
    /// Every window there was, to notice one closing.
    known: Vec<WindowElement>,
    /// Each app group's number (an app's on each display), kept while
    /// app_server runs.
    numbers: Vec<((String, String), u64)>,
    /// Put in a group by hand since: not its leader, which keeps the
    /// group's frame and arrangement.
    pub joining: Vec<WindowElement>,
    /// Joined a group by itself (opened, came back, arrived) and not yet
    /// drawn at the group's size, with since when: not its leader
    /// meanwhile, so the size it opened at isn't the group's (it is in
    /// front, and would lead).
    settling: Vec<(WindowElement, Instant)>,
    /// An arranging command was done to it (`front_of_group`): it leads
    /// its group the next time the groups are made, the others following
    /// it, though one of them comes back from hidden meanwhile.
    leads: Option<WindowElement>,
}

impl Groups {
    pub(super) fn stacks(&self) -> impl Iterator<Item = &[WindowElement]> {
        self.list.iter().map(|(_, group)| group.as_slice())
    }

    /// `w`, on the screen, put away with its workspace before a turn of
    /// upkeep has seen it: away all the same, so back with windows new to
    /// its workspace (an act's, opened there meanwhile), it leads them, as
    /// it would had a turn come between. (A live test switched away 2 ms
    /// after a folder showed, and the act's new folders took it to where
    /// they had opened.)
    pub(crate) fn note_away(&mut self, w: &WindowElement, output: &Output, workspace: u32) {
        if !self.seen.iter().any(|s| &s.window == w) {
            self.seen.push(LastSeen { window: w.clone(), display: output.name(), workspace, group: None });
        }
    }

    /// `w` was put somewhere on purpose (`Request::Place`): it leads its
    /// group from now, drawn at the group's size yet or not, and the
    /// others follow it there.
    pub fn lead(&mut self, w: &WindowElement) {
        self.settling.retain(|(s, _)| s != w);
        self.joining.retain(|j| j != w);
    }

    /// Whether `w` is in a group.
    pub fn has(&self, w: &WindowElement) -> bool {
        self.list.iter().any(|(_, g)| g.contains(w))
    }

    /// The number of `w`'s group, if it is in one.
    pub fn number_of(&self, w: &WindowElement) -> Option<u64> {
        self.list.iter().find(|(_, g)| g.contains(w)).map(|(n, _)| *n)
    }

    /// Each tab's window id and the number of the group whose frame it shares.
    pub(crate) fn tab_groups(&self) -> impl Iterator<Item = (u64, u64)> {
        self.list.iter().flat_map(|(number, group)| group.iter().map(move |window| (window.id(), *number)))
    }

    /// The windows in `w`'s group, back to front (none if it is in none).
    pub fn mates(&self, w: &WindowElement) -> Vec<WindowElement> {
        self.list.iter().find(|(_, g)| g.contains(w)).map(|(_, g)| g.clone()).unwrap_or_default()
    }

    /// `w`'s group's number and its tab's place in it (from the left).
    /// (A window closed since the last turn is in its group till the
    /// next: its tab is gone, so it isn't counted.)
    pub fn place(&self, w: &WindowElement) -> Option<(u64, u32)> {
        use smithay::utils::IsAlive as _;
        let (n, g) = self.list.iter().find(|(_, g)| g.contains(w))?;
        let tabs = in_tab_order(g);
        Some((*n, tabs.iter().filter(|o| o.alive()).position(|o| o == w)? as u32))
    }
}

/// `windows` in the order of their tabs.
pub fn in_tab_order(windows: &[WindowElement]) -> Vec<WindowElement> {
    let mut tabs = windows.to_vec();
    tabs.sort_by_key(|w| (w.meta().tab_order.get(), w.id()));
    tabs
}

/// Give `windows` their tabs' places in this order (after every place
/// given so far, so the group's own order is all that counts).
pub fn set_tab_order(windows: &[WindowElement]) {
    for w in windows {
        w.meta().tab_order.set(next_tab_order());
    }
}

/// Each tab gets the widest requested width if it fits. Otherwise
/// share the frame evenly, giving spare points to the leftmost tabs.
pub fn tab_bar(wanted: &[i32], frame_w: i32) -> Vec<(i32, i32)> {
    let Some(&widest) = wanted.iter().max() else {
        return Vec::new();
    };
    let n = wanted.len() as i32;
    let room = frame_w.max(n);
    let each = widest.min(room / n);
    let extra = if each < widest { room % n } else { 0 };
    (0..n).map(|i| (i * each + i.min(extra), each + i32::from(i < extra))).collect()
}

/// Where a tab `width` wide (its own wanted width: `wanted[index]` once
/// in) goes among tabs wanting `wanted`, on a top `frame_w` wide, when its
/// middle is at `middle` (from the top's left): the place whose slot's
/// middle is nearest, `current` on a tie. Returns the place and that
/// slot's offset and width.
pub fn tab_place(wanted: &[i32], width: i32, frame_w: i32, middle: f64, current: Option<usize>) -> (usize, (i32, i32)) {
    let mut best: Option<(f64, usize, (i32, i32))> = None;
    for i in 0..=wanted.len() {
        let mut with = wanted.to_vec();
        with.insert(i, width);
        let slot = tab_bar(&with, frame_w)[i];
        let d = (slot.0 as f64 + slot.1 as f64 / 2.0 - middle).abs();
        // Half a pixel's slack to the current place, so it doesn't flicker
        // between two equally near.
        let d = if Some(i) == current { d - 0.5 } else { d };
        if best.is_none_or(|(b, _, _)| d < b) {
            best = Some((d, i, slot));
        }
    }
    best.map(|(_, i, s)| (i, s)).unwrap_or((0, (0, width)))
}

/// Each window behind another of its group marked so, to show only its
/// tab: done before drawing (and once a turn, for the pointer), from the
/// stacking order then, so a tab clicked forward is drawn whole at once.
/// A window being put in a group by hand (`Decoration::docked`) shows
/// only its tab, and isn't its group's front until it has drawn at the
/// group's size; nor is one come to the front with something new to draw
/// (`Decoration::fronting`) until it has. Meanwhile its group's frame
/// shows the window it showed as the wait began, if it still can, else
/// the next one down that can; with none that can, it shows now (design
/// review, 2026-12-19, FIX 3's finding 3). A window without a buffer
/// (`WindowMeta::no_buffer`), with nothing of it to draw, is marked
/// behind: never its group's front nor the window shown meanwhile, so
/// another of its group that can show is (code review, 2026-12-19, FIX
/// 5's finding 2). Each wait begun is kept for its wake
/// (`AnvilState::arm_waits_begun`), whichever caller marked it: a
/// paint's or `sync_groups`'s. Run at every paint, it allocates nothing
/// for windows in no group, and looks at the rest of the stack only for
/// a wait (code review, 2026-12-19, FIX 4's finding 5).
pub fn mark_behind(space: &Space<WindowElement>) {
    let mut fronts: Vec<u64> = Vec::new();
    // (Each group whose front waits, and the window it shows meanwhile.)
    let mut meanwhile: Vec<(u64, u64)> = Vec::new();
    // (Front first, as the stack is marked.)
    let stack = || space.elements().rev();
    for w in stack().filter(|w| w.decorated()) {
        let mut d = w.decoration();
        let mut shown = false;
        let showing = d.group.and_then(|g| meanwhile.iter().find(|(mg, _)| *mg == g).map(|&(_, m)| m));
        let behind = match d.group {
            _ if d.docked => false,
            // An empty surface cannot carry a bundle panel either.
            Some(_) if w.meta().no_buffer.get() => true,
            Some(g) if d.bundle.as_ref().is_some_and(|s| s.panel) => {
                d.fronting = None;
                fronts.push(g);
                shown = true;
                false
            }
            Some(_) if d.bundle.as_ref().is_some_and(|s| s.hidden) => true,
            Some(g) if fronts.contains(&g) => {
                d.fronting = None;
                true
            }
            // Its group's front waits: only the window shown meanwhile shows.
            Some(g) if showing.is_some() => {
                d.fronting = None;
                if showing == Some(w.id()) {
                    fronts.push(g);
                    shown = true;
                    false
                } else {
                    true
                }
            }
            Some(g) => {
                // The others of its group that can show, under it (none
                // above it can: those are docked or hidden).
                let mates = || stack().filter(|o| o.id() != w.id() && can_show(o, g));
                // (Only with another of its group showing, to keep showing
                // meanwhile: with the one in front closed, or the whole
                // group back from another workspace, it shows at once.)
                let mut mate = None;
                let showing = || {
                    mate = mates().find(|o| o.decoration().shown_front).map(|o| o.id());
                    mate.is_some()
                };
                let at = now();
                let (started, front) = top_turn(&mut d, || waiting_to_draw(w), || size_undrawn(w), showing, at);
                if started {
                    d.showing_meanwhile = mate;
                    BEGUN.with(|b| b.borrow_mut().push((w.clone(), at)));
                }
                if front {
                    fronts.push(g);
                    shown = true;
                } else if let Some(m) = d.showing_meanwhile.filter(|&m| mates().any(|o| o.id() == m)) {
                    meanwhile.push((g, m));
                } else if mates().next().is_none() {
                    // None of its group left that can show: it does, now
                    // (code review, 2026-12-19, FIX 4's finding 3). Else
                    // the next one down that can shows, at its turn.
                    d.fronting = None;
                    d.fronted = true;
                    fronts.push(g);
                    shown = true;
                }
                false
            }
            None => {
                // (Out of a group: it decides again as it joins one. Shown
                // on its own, it is what the frame of a group it leads
                // shows; one that joins another's is cleared as it does,
                // `sync_groups`.)
                d.fronting = None;
                d.fronted = false;
                shown = true;
                false
            }
        };
        if d.fronting.is_none() {
            d.showing_meanwhile = None;
        }
        d.behind = behind;
        // (Never a window with nothing to show: before its first content
        // or unmapped since; code review, 2026-12-19, FIX 4's finding 2
        // and FIX 5's finding 2.)
        d.shown_front = shown && !w.meta().no_buffer.get();
    }
}

/// `o` is of group `g` and can show in its frame: not being put in by
/// hand, nor hidden in a bundle, and with a buffer now.
fn can_show(o: &WindowElement, g: u64) -> bool {
    if !o.decorated() || o.meta().no_buffer.get() {
        return false;
    }
    let d = o.decoration();
    d.group == Some(g) && !d.docked && !d.bundle.as_ref().is_some_and(|s| s.hidden)
}

thread_local! {
    /// Each wait to show begun (`Decoration::fronting`) and when, till its
    /// wake is armed (`AnvilState::arm_waits_begun`).
    static BEGUN: std::cell::RefCell<Vec<(WindowElement, Instant)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// How long a window come to the front of its group waits to have drawn
/// before it shows anyway (`Decoration::fronting`).
pub const FRONTING: Duration = Duration::from_millis(100);

/// The time `mark_behind` goes by: now, or in a test the time it holds
/// (`hold_time`), so when a wait runs out is the test's to say.
fn now() -> Instant {
    #[cfg(test)]
    if let Some(at) = HELD_TIME.with(std::cell::Cell::get) {
        return at;
    }
    Instant::now()
}

#[cfg(test)]
thread_local! {
    static HELD_TIME: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// The time `mark_behind` goes by on this thread from now on (`None`:
/// the clock's again).
#[cfg(test)]
pub(crate) fn hold_time(at: Option<Instant>) {
    HELD_TIME.with(|held| held.set(at));
}

/// The turn in `mark_behind` of a window at the top of its group, at
/// `now`: whether it starts waiting to draw (coming from behind, or never
/// yet its group's front, with something new to draw and another of its
/// group showing, to show meanwhile), and whether it is its group's front now (not
/// waiting). It waits for something new to draw (`waiting`), or, not
/// drawn at its group's size yet (`off_size`), for a commit at that size
/// whether it asked for a frame or not; at most `FRONTING` from when it
/// came forward either way. Once it has been the front it waits no more
/// (till it leaves the screen or its group, `Decoration::fronted`):
/// a window whose wait ended as it drew (`drew_while_fronting`) asked
/// for its next frame as it did, and taken for one coming to the front
/// again it was held back after every frame, the window under it
/// showing: a busy Terminal (an agent streaming) brought to the front
/// after an upgrade (when no window has been the front yet) didn't show
/// for seconds (Ben, 2026-11-05).
fn top_turn(d: &mut super::deco::Decoration, waiting: impl FnOnce() -> bool, off_size: impl FnOnce() -> bool, others: impl FnOnce() -> bool, now: Instant) -> (bool, bool) {
    let mut started = false;
    // (Coming from behind, or new to the group: one that opened into it
    // mid-drag drew the size it was asked as the drag moved on, auto-fuzz
    // seed 16.)
    if (d.behind || !d.fronted) && d.fronting.is_none() && others() {
        let size = off_size();
        if size || waiting() {
            d.fronting = Some(now);
            d.fronting_size = size;
            started = true;
        }
    }
    if d.fronting.is_some_and(|t| now.duration_since(t) >= FRONTING) {
        d.fronting = None;
    }
    let front = d.fronting.is_none();
    if front {
        d.fronted = true;
    }
    (started, front)
}

/// The window waiting to draw before it shows (`Decoration::fronting`)
/// has drawn, `at_size` (its group's) or not: it shows, and has been its
/// group's front from now on, unless it waits for its group's size and
/// drew another. Whether it stopped waiting.
pub fn drew_while_fronting(d: &mut super::deco::Decoration, at_size: bool) -> bool {
    if d.fronting.is_none() || (d.fronting_size && !at_size) {
        return false;
    }
    d.fronting = None;
    d.showing_meanwhile = None;
    d.fronted = true;
    true
}

/// It was asked for a size (its group's, as it joined or came forward)
/// and what it has drawn is another: its window geometry as committed,
/// not the size it last acknowledged, which a program can answer and
/// then draw at another (an axis asked as 0 is the program's to choose).
/// It borrows no decoration, so it is asked with one in hand.
pub(crate) fn size_undrawn(w: &WindowElement) -> bool {
    let WindowSurface::Wayland(t) = w.0.underlying_surface();
    let Some(asked) = t.with_pending_state(|s| s.size) else { return false };
    let drawn = w.0.geometry().size;
    (asked.w > 0 && drawn.w != asked.w) || (asked.h > 0 && drawn.h != asked.h)
}

/// Its client asked for a frame callback and hasn't had it: it has
/// something new to draw.
fn waiting_to_draw(w: &WindowElement) -> bool {
    use smithay::wayland::compositor::{SurfaceAttributes, with_states};
    w.wl_surface().is_some_and(|s| with_states(&s, |st| !st.cached_state.get::<SurfaceAttributes>().current().frame_callbacks.is_empty()))
}

/// A dialog or panel, not a document window: it names a parent, is a
/// modal xdg-dialog, or is tagged `floating` (the kit's
/// `WindowOptions::dialog`, Quick Look). (Not any xdg-dialog: GTK 4 gives
/// every window one, its main windows too.)
pub(crate) fn is_dialog(t: &smithay::wayland::shell::xdg::ToplevelSurface) -> bool {
    use smithay::wayland::{
        compositor,
        shell::xdg::{XdgToplevelSurfaceData, dialog::ToplevelDialogHint},
        xdg_toplevel_tag::XdgToplevelTagSurfaceData,
    };
    t.parent().is_some()
        || compositor::with_states(t.wl_surface(), |s| {
            s.data_map.get::<XdgToplevelSurfaceData>().is_some_and(|d| d.lock().unwrap().dialog_hint == ToplevelDialogHint::Modal)
                || s.data_map.get::<XdgToplevelTagSurfaceData>().is_some_and(|d| d.tag().is_some_and(|t| t.split_whitespace().any(|t| t == "floating")))
        })
}

/// Dialog placement is independent of modality. A plain dialog whose
/// app explicitly chose no parent can go behind the app's other windows.
pub(crate) fn placed_as_dialog(w: &WindowElement) -> bool {
    use smithay::wayland::{compositor, xdg_toplevel_tag::XdgToplevelTagSurfaceData};
    let WindowSurface::Wayland(t) = w.0.underlying_surface();
    t.parent().is_some()
        || is_parentless_alert(w)
        || compositor::with_states(t.wl_surface(), |s| {
            s.data_map.get::<XdgToplevelTagSurfaceData>().is_some_and(|d| d.tag().is_some_and(|tags| tags.split_whitespace().any(|tag| tag == "independent-dialog")))
        })
}

/// An alert that names no parent: a modal xdg-dialog of a fixed size
/// (the kit's alerts, a toolkit's parentless message box).
pub(crate) fn is_parentless_alert(w: &WindowElement) -> bool {
    use smithay::wayland::{
        compositor,
        shell::xdg::{XdgToplevelSurfaceData, dialog::ToplevelDialogHint},
    };
    let WindowSurface::Wayland(t) = w.0.underlying_surface();
    t.parent().is_none() && compositor::with_states(t.wl_surface(), |s| s.data_map.get::<XdgToplevelSurfaceData>().is_some_and(|d| d.lock().unwrap().dialog_hint == ToplevelDialogHint::Modal))
}

/// An alert or a confirmation: a modal xdg-dialog (the kit's
/// `WindowOptions::alert`, a toolkit's message box), naming a parent or
/// not. The one kind of window kept over others without being asked
/// (`keep_alerts_above`): a question hidden under a tile leaves its app
/// answering nothing, with nothing to say why.
pub(crate) fn is_alert(w: &WindowElement) -> bool {
    use smithay::wayland::{
        compositor,
        shell::xdg::{XdgToplevelSurfaceData, dialog::ToplevelDialogHint},
    };
    let WindowSurface::Wayland(t) = w.0.underlying_surface();
    compositor::with_states(t.wl_surface(), |s| s.data_map.get::<XdgToplevelSurfaceData>().is_some_and(|d| d.lock().unwrap().dialog_hint == ToplevelDialogHint::Modal))
}

/// The frame size `w` was asked for and hasn't drawn yet, if any.
pub(crate) fn size_on_the_way(w: &WindowElement) -> Option<Size<i32, Logical>> {
    let WindowSurface::Wayland(t) = w.0.underlying_surface();
    let asked = t.with_pending_state(|s| s.size)?;
    let drawn = t.with_committed_state(|s| s.and_then(|s| s.size));
    // (Outside the surface's lock: `outer_size` takes it too.)
    (drawn != Some(asked)).then(|| w.outer_size(asked))
}

/// `w` at `frame` and drawn at its size.
fn drawn_at(space: &Space<WindowElement>, w: &WindowElement, frame: Rectangle<i32, Logical>) -> bool {
    space.element_geometry(w) == Some(frame) && size_on_the_way(w).is_none()
}

/// Ask `w` again for the size it was asked for and drew otherwise, once
/// it has answered.
fn ask_again(w: &WindowElement) {
    let WindowSurface::Wayland(t) = w.0.underlying_surface();
    if t.is_initial_configure_sent() && !super::grabs::awaiting_ack(t) {
        t.send_configure();
    }
}

/// Whether a group may take `w`, wherever it is yet (`groupable`): a
/// document window, not a dialog, a picture in picture or one of a fixed
/// size (a panel, which floats).
fn may_group(w: &WindowElement) -> bool {
    let WindowSurface::Wayland(t) = w.0.underlying_surface();
    !w.meta().pip.get() && !is_dialog(t) && resizable(w)
}

/// Whether a group takes `w` as the workspace it is on shows: one that may
/// be in a group, and isn't minimized (`mates_to_be`).
fn comes_back(w: &WindowElement) -> bool {
    !w.meta().minimized.get() && may_group(w)
}

/// The smallest frame `w` can be (its app's minimum, with the tab and border).
pub(crate) fn least_frame(w: &WindowElement) -> Size<i32, Logical> {
    use smithay::wayland::{compositor::with_states, shell::xdg::SurfaceCachedState};
    let content = w.wl_surface().map(|s| with_states(&s, |st| st.cached_state.get::<SurfaceCachedState>().current().min_size)).unwrap_or_default();
    // (A point of what it draws each way at least, inside its tab and
    // border: an app that says no least size was given a frame its tab
    // and border filled, with nothing of it in it: Astra's review,
    // 2026-11-29. The sum saturating: `least_outer`.)
    let extra = if w.decorated() { super::deco::extra_size() } else { Size::default() };
    super::tiling::least_outer(content, extra)
}

/// How long a window put in a group by hand shows only its tab, at most,
/// while it draws at the group's size.
const DOCKING: Duration = Duration::from_millis(400);

/// How long a window that joined a group by itself is given to draw at
/// the group's size before it may lead the group anyway (an app that
/// won't).
const SETTLING: Duration = Duration::from_secs(2);

impl<BackendData: Backend> AnvilState<BackendData> {
    /// A window in a group but not its front one: arranging commands
    /// move the front one and the rest follow.
    pub fn behind_in_group(&self, w: &WindowElement) -> bool {
        self.front_in_group(w).is_some_and(|front| front != *w)
    }

    /// The window whose frame a placement request should move.
    pub(crate) fn front_in_group(&self, w: &WindowElement) -> Option<WindowElement> {
        let mates = self.groups.mates(w);
        if mates.is_empty() {
            return None;
        }
        self.space.elements().rev().find(|o| !o.meta().no_buffer.get() && mates.contains(o)).cloned()
    }

    /// A window behind others in its group to the front of it, as
    /// clicking its tab does, before an arranging command is done to it:
    /// the group follows its front window, and would put it back.
    pub fn front_of_group(&mut self, w: &WindowElement) {
        if self.behind_in_group(w) {
            self.space.raise_element(w, false);
            return;
        }
        // A group made by hand that its mate, just shown again, is about
        // to form again (not in the groups till they're next made): `w`
        // in front of it, and leading the group as it forms. (The group
        // followed the mate back from hidden, in front, pulling `w` out of
        // the tile it was just put in.) Only then: an app's own grouping
        // forms and changes all the time, auto-tiled most of all.
        if !self.groups.mates(w).is_empty() || !matches!(self.group_key(w), Some(GroupKey::Id(_))) {
            return;
        }
        let mates = self.mates_to_be(w);
        if mates.is_empty() {
            return;
        }
        if self.space.elements().rev().find(|o| *o == w || mates.contains(o)).is_some_and(|f| f != w) {
            self.space.raise_element(w, false);
        }
        self.groups.leads = Some(w.clone());
    }

    /// Whether `app_id`'s windows are grouped (the default).
    pub fn groups_app(&self, app_id: &str) -> bool {
        !app_id.is_empty() && !self.settings.tiling.ungrouped_apps.iter().any(|a| a == app_id)
    }

    /// Whether `w` can be in a group: a document window (not a dialog,
    /// panel or fullscreen), once it has shown and been put in its place,
    /// which may be where it was before a restart (before then it isn't
    /// there yet, and would lead its group off to that place).
    pub fn groupable(&self, w: &WindowElement) -> bool {
        w.meta().placed.get() && w.decorated() && may_group(w)
    }

    /// `w`'s group as it is about to be: its mates on screen
    /// (`Groups::mates`), else, while it is just coming back (from another
    /// workspace or display, before the groups are next made), the windows
    /// with its group's key on its display showing there, coming back
    /// with it.
    pub(crate) fn mates_to_be(&self, w: &WindowElement) -> Vec<WindowElement> {
        let mates = self.groups.mates(w);
        if !mates.is_empty() {
            return mates;
        }
        // (Only windows a group takes, as `groupable`: a panel of an app
        // that groups its windows, floating, is no mate. Rex's Hosts and
        // Ports was, and its least size held the main window bigger than
        // every tile it was put in: the tiling lint, 2026-11-28.)
        if !may_group(w) {
            return Vec::new();
        }
        let Some(key) = self.group_key(w) else { return Vec::new() };
        let display = self.display_of(w);
        // (Where a window is, a search through them all, only of those
        // with its key.)
        self.space
            .elements()
            .chain(self.parked.0.borrow().iter())
            .filter(|o| *o != w && comes_back(o) && self.group_key(o).as_ref() == Some(&key) && self.shown_on(o).is_some_and(|on| Some(on) == display))
            .cloned()
            .collect()
    }

    /// `least_frame` of each of `of`, their groups as they are about to be
    /// (`mates_to_be`) worked out once for them all. Every tile's is asked
    /// at each frame while an edge's outline shows (`snap_laid_still`),
    /// and one by one, each would look through all the windows for its
    /// mates.
    pub(super) fn least_frames<'a>(&self, of: impl Iterator<Item = &'a WindowElement>) -> Vec<Size<i32, Logical>> {
        let mut grouped: HashMap<u64, Size<i32, Logical>> = HashMap::new();
        for (_, g) in &self.groups.list {
            let least = least_content_of(g.iter());
            grouped.extend(g.iter().map(|w| (w.id(), least)));
        }
        let parked = self.parked.0.borrow();
        let mut by_key: HashMap<GroupKey, Vec<&WindowElement>> = HashMap::new();
        for o in self.space.elements().chain(parked.iter()).filter(|o| comes_back(o)) {
            if let Some(key) = self.group_key(o) {
                by_key.entry(key).or_default().push(o);
            }
        }
        let mut shown: HashMap<u64, Option<Output>> = HashMap::new();
        of.map(|w| {
            if let Some(least) = grouped.get(&w.id()) {
                return least_framed(w, *least);
            }
            let key = if may_group(w) { self.group_key(w) } else { None };
            let alike = key.and_then(|key| by_key.get(&key)).map_or(&[][..], Vec::as_slice);
            if alike.iter().all(|o| *o == w) {
                return least_framed(w, least_content(w));
            }
            let display = self.display_of(w);
            let mates = alike.iter().copied().filter(|o| {
                let on = shown.entry(o.id()).or_insert_with(|| self.shown_on(o));
                *o != w && on.is_some() && *on == display
            });
            least_framed(w, least_content_of(mates.chain([w])))
        })
        .collect()
    }

    /// The size (of its content) a window coming back from a restart with
    /// `grouping` is to be asked at its first commit, if it comes back
    /// into a group on screen on `display`: the group's as it is now (on
    /// its way, mid-drag), not the size it was saved at, so it never draws
    /// another first (auto-fuzz seed 16: a StyledEdit back during a drag,
    /// drawn in front at 290 px for a look while its group was 533).
    pub(crate) fn returning_group_size(&self, w: &WindowElement, grouping: &Grouping, display: Option<&smithay::output::Output>) -> Option<Size<i32, Logical>> {
        // A dialog is never a tab of its app's group: it comes back at its
        // own size (Passwords' Apps Allowed came back the size of the main
        // window, wider than the screen, 2026-11-15).
        let WindowSurface::Wayland(t) = w.0.underlying_surface();
        if is_dialog(t) {
            return None;
        }
        let app = w.app_id();
        let key = match grouping {
            Grouping::With(k) => k.clone(),
            Grouping::Auto if !app.is_empty() && (self.groups_app(&app) || self.in_focus_mode(w)) => GroupKey::App(app),
            _ => return None,
        };
        let lead = self
            .space
            .elements()
            .rev()
            .find(|o| *o != w && self.groupable(o) && !o.meta().minimized.get() && self.group_key(o).as_ref() == Some(&key) && display.is_none_or(|d| self.window_output(o).as_ref() == Some(d)))?;
        let WindowSurface::Wayland(t) = lead.0.underlying_surface();
        t.with_pending_state(|s| s.size).or_else(|| t.with_committed_state(|s| s.and_then(|s| s.size)))
    }

    /// What `w` groups by, if anything. In Focus mode (`modes`) an app's
    /// windows are grouped whether or not the app groups them elsewhere,
    /// but a window taken out of its group (`Alone`) stays out: Focus
    /// shows it on its own, the app's others not its tabs (Ben,
    /// 2026-11-06: "in focus mode an ungrouped window for the same app
    /// should get its own focus without the other window tabs").
    pub fn group_key(&self, w: &WindowElement) -> Option<GroupKey> {
        self.group_key_in(w, || self.in_focus_mode(w))
    }

    pub(super) fn group_key_in(&self, w: &WindowElement, focus: impl FnOnce() -> bool) -> Option<GroupKey> {
        let grouping = w.meta().grouping.borrow().clone();
        match grouping {
            Grouping::Auto => {
                let mut app = w.app_id();
                if app.is_empty() {
                    // A null buffer clears the xdg app ID. Keep only the
                    // tab's group until its client supplies a new ID.
                    let group = self.groups.number_of(w)?;
                    let ((previous, _), _) = self.groups.numbers.iter().find(|(_, n)| *n == group)?;
                    app.clone_from(previous);
                }
                (focus() || self.groups_app(&app)).then_some(GroupKey::App(app))
            }
            Grouping::Alone => None,
            Grouping::With(k) => Some(k),
        }
    }

    /// The groups on screen now, each back to front, with their keys and
    /// displays: each display's workspace has its own (an app's windows
    /// on two displays are two groups, not pulled onto one).
    fn current_groups(&self) -> (Vec<WindowElement>, Vec<((GroupKey, String), Vec<WindowElement>)>) {
        let loose = self.tab_drag.as_ref().and_then(|d| d.loose().then(|| d.window.clone()));
        let seen: Vec<WindowElement> = self.space.elements().filter(|w| self.groupable(w)).cloned().collect();
        let mut by_key: Vec<((GroupKey, String), Vec<WindowElement>)> = Vec::new();
        // (Not the window being dragged on its own: it is in no group
        // until it is let go.)
        for w in seen.iter().filter(|w| Some(*w) != loose.as_ref()) {
            let Some(key) = self.group_key(w) else { continue };
            let key = (key, self.group_display(w));
            match by_key.iter_mut().find(|(k, _)| *k == key) {
                Some((_, g)) => g.push(w.clone()),
                None => by_key.push((key, vec![w.clone()])),
            }
        }
        (seen, by_key.into_iter().filter(|(_, g)| g.len() > 1).collect())
    }

    /// The display `w` groups on: the one under the middle of its frame
    /// (the one it is on its way to, `heading_frame`);
    /// with that off every display (straddling two), the one the first of
    /// it, its group and the window it was put with (by window id) is on,
    /// the same for all of them, so a group's windows aren't split by
    /// their sizes' few points (Terminal's grid).
    pub(super) fn group_display(&self, w: &WindowElement) -> String {
        let under = |o: &WindowElement| self.heading_frame(o).and_then(|f| self.space.output_under((f.loc + f.size.downscale(2).to_point()).to_f64()).next().cloned());
        if let Some(o) = under(w) {
            return o.name();
        }
        let with = w.meta().put_with.get().and_then(|id| self.space.elements().find(|o| o.id() == id).cloned());
        let first = self.groups.mates(w).into_iter().chain(with).chain(std::iter::once(w.clone())).min_by_key(|o| o.id()).unwrap_or_else(|| w.clone());
        self.window_output(&first).map(|o| o.name()).unwrap_or_default()
    }

    /// Hand-made groups down to one window, and guests of an app with no
    /// windows grouping by themselves any more on their display (each
    /// display's are its own groups): those windows on their own (they
    /// don't fall into another group by surprise).
    pub(super) fn dissolve_lone(&self) {
        let all = self.all_windows();
        let groupings: Vec<Grouping> = all.iter().map(|w| w.meta().grouping.borrow().clone()).collect();
        for (w, g) in all.iter().zip(&groupings) {
            let lone = match g {
                Grouping::With(GroupKey::Id(_)) => groupings.iter().filter(|o| *o == g).count() < 2,
                Grouping::With(GroupKey::App(a)) => {
                    let here = self.display_of(w);
                    !all.iter().zip(&groupings).any(|(o, og)| *og == Grouping::Auto && o.app_id() == *a && self.display_of(o) == here)
                }
                _ => false,
            };
            if lone {
                *w.meta().grouping.borrow_mut() = Grouping::Alone;
            }
        }
    }

    /// What is left of a group when `leaving` leave it (taken out, put in
    /// another, closed): if they were guests in an app's group with none
    /// of that app's own windows left among them, a group of their own,
    /// as if made by hand (just one, on its own), rather than coming
    /// apart or going after that app's windows elsewhere.
    fn hand_down(&self, leaving: &[WindowElement]) {
        for (_, g) in &self.groups.list {
            if !g.iter().any(|w| leaving.contains(w)) {
                continue;
            }
            let rest: Vec<&WindowElement> = g.iter().filter(|w| !leaving.contains(w)).collect();
            if !matches!(rest.first().and_then(|w| self.group_key(w)), Some(GroupKey::App(_))) || rest.iter().any(|w| *w.meta().grouping.borrow() == Grouping::Auto) {
                continue;
            }
            let to = if rest.len() > 1 { Grouping::With(GroupKey::Id(new_group_id())) } else { Grouping::Alone };
            for w in rest {
                *w.meta().grouping.borrow_mut() = to.clone();
            }
        }
    }

    /// Bring each group together (see the module's notes). One placement
    /// pass (`in_placing_pass`): an act a window's group completes is
    /// raised once the groups are all known.
    pub fn sync_groups(&mut self) {
        self.in_placing_pass(Self::sync_groups_now);
    }

    fn sync_groups_now(&mut self) {
        let all = self.all_windows();
        let closed: Vec<WindowElement> = self.groups.known.iter().filter(|w| !all.contains(w)).cloned().collect();
        if !closed.is_empty() {
            self.hand_down(&closed);
            self.dissolve_lone();
        }
        let (seen, groups) = self.current_groups();
        // A mapped window belongs to the workspace its display shows.
        // Its saved workspace can still be the one it left.
        let shown: Vec<_> = if seen.is_empty() { Vec::new() } else { self.space.outputs().map(|o| (o.name(), self.showing(o))).collect() };
        let workspace_on = |display: &str| shown.iter().find(|(d, _)| d == display).map_or(0, |(_, ws)| *ws);
        let before = std::mem::take(&mut self.groups);
        let resizing = self.resizing();
        let dragged = self.tab_drag.as_ref().map(|d| d.window.clone());
        let was_settling = |w: &WindowElement| before.settling.iter().find(|(s, _)| s == w).map(|(_, since)| *since);
        let mut numbers = before.numbers.clone();
        let mut list = Vec::new();
        let mut settling = Vec::new();
        // The windows new to their group: their alerts and dialogs go over
        // them where the group is, once the groups are all known.
        let mut fresh: Vec<WindowElement> = Vec::new();
        for ((key, display), g) in &groups {
            let number_before = match key {
                GroupKey::Id(n) => Some(*n),
                GroupKey::App(app) => before.numbers.iter().find(|((a, d), _)| a == app && d == display).map(|(_, n)| *n),
            };
            let workspace = workspace_on(display);
            let here = |s: &LastSeen| s.workspace == workspace && &s.display == display;
            let previous = |w: &WindowElement| before.seen.iter().find(|s| &s.window == w && here(s));
            let was_member = |w: &WindowElement| number_before.is_some_and(|n| previous(w).and_then(|s| s.group) == Some(n));
            // A tab without a buffer still belongs to the group, but its
            // empty geometry must never size the windows that are showing.
            let drawn = |w: &&WindowElement| !w.meta().no_buffer.get();
            let Some(visible) = g.iter().rev().find(drawn) else {
                if let Some(number) = number_before {
                    list.push((number, g.clone()));
                }
                continue;
            };
            let leads = |w: &&WindowElement| drawn(w) && !before.joining.contains(w) && was_settling(w).is_none();
            // Auto-tiled, its tile says where the group is: the window in
            // it leads (one just back from a restart too, settling or not);
            // if two are (one put in by its tab from a tile of its own),
            // the one that was there first.
            let tiled: Vec<WindowElement> = g.iter().filter(drawn).filter(|w| self.tree_of(w).is_some()).cloned().collect();
            let pool = if tiled.is_empty() { g } else { &tiled };
            // (Arranged by a command, where nothing auto-tiles: the tile
            // says where an auto-tiled group is.)
            let arranged = before.leads.as_ref().filter(drawn).filter(|l| tiled.is_empty() && pool.contains(l));
            let leader = arranged
                .or_else(|| pool.iter().rev().filter(leads).find(|w| was_member(w)))
                .or_else(|| pool.iter().rev().filter(leads).find(|w| previous(w).is_some()))
                .or_else(|| tiled.last())
                .unwrap_or(visible)
                .clone();
            let joined = fresh.len();
            fresh.extend(g.iter().filter(|w| !was_member(w)).cloned());
            // One come into the group, from another or from none, other
            // than the one whose frame the group takes: it decides again
            // whether it waits to show (`Decoration::fronted`), and isn't
            // the window the frame showed. Whatever wait it had was its
            // old group's (code review, 2026-12-19, FIX 4's findings 1
            // and 2). The leader keeps what it was: shown, it doesn't
            // wait as others join it.
            for w in fresh[joined..].iter().filter(|w| **w != leader && w.decorated()) {
                let mut d = w.decoration();
                d.fronted = false;
                d.fronting = None;
                d.showing_meanwhile = None;
                d.shown_front = false;
            }
            // Floated by hand, a group floats as one: a window that joins
            // it (one the app opens, grouped by its app) floats too, else
            // it was a tile at the floating group's frame, over the tiles
            // beside. (Tiled by hand is what a tile is anyway: not handed
            // on.)
            if Self::float_override(&leader) == Some(true) {
                for w in g.iter().filter(|w| Self::float_override(w).is_none()) {
                    Self::restore_float_override(w, Some(true));
                }
            }
            let Some(mut frame) = self.space.element_geometry(&leader) else { continue };
            // Where it is going, not the size it is leaving: a window that
            // has just joined (opened, come back, arrived) leads from the
            // next turn, before it has drawn at the group's size, and the
            // others would follow its old one, for a frame (a flicker) or
            // for good if it left again first (Twitcher passing it over).
            if let Some(size) = size_on_the_way(&leader) {
                frame.size = size;
            }
            // A window that needed more room than the group's tile has
            // left it: tiled, the group is its tile's size again.
            let lost = number_before.is_some_and(|n| before.seen.iter().any(|s| s.group == Some(n) && here(s) && !g.contains(&s.window)));
            if lost && !resizing && self.back_to_tile(&leader) {
                let Some(now) = self.space.element_geometry(&leader) else { continue };
                frame = now;
                if let Some(size) = size_on_the_way(&leader) {
                    frame.size = size;
                }
            }
            // No smaller than any of them can be (different apps' windows
            // put together by hand), so they are all one size: the leader
            // too, once no grab is sizing it.
            let least = g.iter().map(least_frame).fold(frame.size, |a, b| Size::from((a.w.max(b.w), a.h.max(b.h))));
            if least != frame.size && !resizing {
                frame.size = least;
                self.join_group(&leader, frame, resizing);
            }
            for w in g.iter().filter(|w| **w != leader) {
                if let Some(own) = w.meta().arrived.take()
                    && own != frame
                {
                    // (What it takes: the leader's arrangement, given it
                    // below.)
                    let (own_arrangement, worn) = (Self::arrangement_of(w), Self::arrangement_of(&leader));
                    w.meta().joined.set(Some(crate::desktop::Joined { own, own_arrangement, group: frame, worn }));
                    super::tiling::note_joined(w, frame);
                }
                // New to the group by itself: it settles (see `Groups`),
                // asked again if its app drew another size anyway (its
                // own resize crossing the group's).
                let new = !was_member(w) && !before.joining.contains(w);
                // One new to the group is asked for its size even while an
                // edge is dragged (one size on the way at a time): else, in
                // front of the group, it was drawn at its own size till the
                // drag ended, and waited for nothing (`mark_behind`'s
                // fronting waits only for a size asked; auto-fuzz seed 16:
                // a StyledEdit window opening into a group mid-drag).
                let ask_now = resizing && (new || was_settling(w).is_some()) && size_on_the_way(w).is_none() && !drawn_at(&self.space, w, frame);
                self.join_group(w, frame, resizing && !ask_now);
                self.share_arrangement(&leader, w);
                if let Some(since) = was_settling(w).or_else(|| new.then(Instant::now))
                    && !drawn_at(&self.space, w, frame)
                {
                    let since = if resizing { Instant::now() } else { since };
                    if since.elapsed() < SETTLING {
                        settling.push((w.clone(), since));
                    }
                    if !resizing && size_on_the_way(w).is_none() && self.space.element_geometry(w).is_some_and(|g| g.size != frame.size) {
                        ask_again(w);
                    }
                }
            }
            self.keep_together(g);
            let number = match key {
                GroupKey::Id(n) => *n,
                GroupKey::App(app) => match numbers.iter().find(|((a, d), _)| a == app && d == display) {
                    Some((_, n)) => *n,
                    None => {
                        let n = new_group_id();
                        numbers.push(((app.clone(), display.clone()), n));
                        n
                    }
                },
            };
            self.lay_tabs(g, frame);
            list.push((number, g.clone()));
        }
        for w in self.space.elements() {
            // (Before borrowing the decoration: `outer_size` borrows it.)
            let docked = w.decoration().docked;
            let drawn = docked && size_on_the_way(w).is_none();
            let mut d = w.decoration();
            d.group = list.iter().find(|(_, g)| g.contains(w)).map(|(n, _)| *n);
            // In now, and drawn at the group's size (or given long enough).
            if d.docked && Some(w) != dragged.as_ref() && d.docked_since.is_none_or(|t| drawn || t.elapsed() > DOCKING) {
                d.docked = false;
                d.docked_since = None;
            }
        }
        // Out of a group now (closed down to one, taken out, ungrouped,
        // minimized): its tab back to its own width, at the left; and a
        // group that came apart still on screen stepped out like a
        // cascade, so the windows it hid show. (Not the window being
        // dragged: its tab is the drag's.)
        let left: Vec<(WindowElement, u64)> =
            before.list.iter().flat_map(|(n, g)| g.iter().map(move |w| (w.clone(), *n))).filter(|(w, _)| !list.iter().any(|(_, g)| g.contains(w)) && Some(w) != dragged.as_ref()).collect();
        for (w, _) in &left {
            let mut d = w.decoration();
            if d.tab_width.take().is_some() {
                d.tab_offset = 0;
            }
            // Come apart around it while it shows (the others closed, or
            // gone elsewhere): the frame it took is its own now, not one
            // to leave for the one it had when it arrived, next time it
            // comes back on its own (`unpark`). (Not one hidden or gone to
            // another workspace: that is leaving it.)
            drop(d);
            if self.space.element_location(w).is_some() {
                w.meta().joined.set(None);
            }
        }
        // Tiled, it had the group's size; on its own, its tile's.
        if !resizing {
            for (w, _) in &left {
                self.back_to_tile(w);
            }
        }
        let mut stacked: Vec<(u64, Rectangle<i32, Logical>)> = Vec::new();
        let mut apart: Vec<&(WindowElement, u64)> = left.iter().filter(|(w, _)| self.space.element_location(w).is_some()).collect();
        apart.sort_by_key(|(w, _)| w.id());
        for (w, n) in apart {
            let Some(frame) = self.space.element_geometry(w) else { continue };
            let under = stacked.iter().filter(|(o, f)| o == n && f.loc == frame.loc).count() as i32;
            stacked.push((*n, frame));
            if under > 0 {
                self.space.relocate_element(w, frame.loc + Point::from((under * CASCADE, under * CASCADE)));
            }
        }
        // Only the turn it came back in counts as arriving.
        for w in self.space.elements() {
            w.meta().arrived.set(None);
        }
        // A window put in a group by hand is one of it from now on, if it
        // made it in (else it may still: it is being placed).
        let joining = before.joining.into_iter().filter(|w| w.alive() && !list.iter().any(|(_, g)| g.contains(w))).collect();
        let mut last_seen = before.seen;
        last_seen.retain(|s| s.window.alive() && self.space.element_location(&s.window).is_none() && !s.window.meta().minimized.get());
        last_seen.extend(seen.into_iter().map(|window| {
            let display = self.group_display(&window);
            let workspace = workspace_on(&display);
            let group = window.decoration().group;
            LastSeen { window, display, workspace, group }
        }));
        // Groups made or changed: auto-tiling looks again (a group is one
        // tile, its front window's; a window put in one by hand had let go
        // of its own tile and was neither tiled nor floating till
        // something else moved the tiles; tile-qa, seed 75).
        // (Compared in place, nothing made: this is each tick's.)
        let same = list.len() == before.list.len() && list.iter().all(|(k, g)| before.list.iter().any(|(bk, bg)| bk == k && bg.len() == g.len() && g.iter().all(|w| bg.contains(w))));
        if !same {
            self.bundles.changed();
            self.auto.changed();
        }
        self.groups = Groups { seen: last_seen, list, known: all, numbers, joining, settling, leads: None };
        // Its alerts and dialogs over a window new to its group, where the
        // group is (a new folder's alert stayed where the folder opened,
        // before it went into Tracker's group; one put in by hand was
        // moved before this, `put_in_group`). Not while the groups were
        // being made: a window an act raised meanwhile was moved behind
        // `keep_together`'s back (design review, 2026-12-19, #8).
        for w in fresh {
            if let Some(surface) = w.wl_surface().map(std::borrow::Cow::into_owned) {
                self.recentre_children(&surface);
            }
        }
        mark_behind(&self.space);
        self.arm_waits_begun();
    }

    /// Each window that began to wait to show (`Decoration::fronting`)
    /// since this was last done, by a paint's `mark_behind` or this
    /// module's: told to draw now, not when its frame callback is next due
    /// (a second), and the screen woken once at the wait's own deadline,
    /// `FRONTING` from when it began, so it shows then if nothing has
    /// come. A wait first seen by a paint was never woken for, and the
    /// screen could rest on the old front (code review, 2026-12-19, FIX
    /// 3's finding 9). Done each turn of the loop (`tick`, before it waits
    /// for its own time) and after `sync_groups`: once for each wait,
    /// never again for the frames after. Nothing to do, most turns.
    pub(crate) fn arm_waits_begun(&mut self) {
        let begun = BEGUN.with(|b| std::mem::take(&mut *b.borrow_mut()));
        if begun.is_empty() {
            return;
        }
        let time: Duration = self.clock.now().into();
        for (w, at) in begun {
            // (Ended already, or begun again since: that one has its own.)
            if !w.alive() || !w.decorated() || w.decoration().fronting != Some(at) {
                continue;
            }
            if let Some(output) = self.window_output(&w) {
                w.send_frame(&output, time, None, |_, _| Some(output.clone()));
            }
            let _ = self.handle.insert_source(smithay::reexports::calloop::timer::Timer::from_deadline(at + FRONTING), |_, _, state| {
                state.backend_data.wake(None);
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            });
        }
    }

    /// A tiled window its group made bigger than its tile (a group is no
    /// smaller than any of its windows can be), now that the window that
    /// needed it has gone: its tile's size again. True if it was asked.
    fn back_to_tile(&mut self, w: &WindowElement) -> bool {
        if self.tree_of(w).is_some() || self.is_zoomed(w) || size_on_the_way(w).is_some() {
            return false;
        }
        let (Some(now), Some(fit)) = (self.space.element_geometry(w), self.tile_frame(w)) else { return false };
        if now.size.w <= fit.size.w && now.size.h <= fit.size.h {
            return false;
        }
        self.refit(w);
        true
    }

    /// A window's edge or corner being dragged: windows' sizes wait till
    /// it is let go. (Not any grab: a menu's lasts until the pointer next
    /// moves, and a button held down is one.)
    fn resizing(&self) -> bool {
        let pointer = self.pointer.with_grab(|_, g| g.is::<PointerResizeSurfaceGrab<BackendData>>());
        let touch = self.seat.get_touch().and_then(|t| t.with_grab(|_, g| g.is::<TouchResizeSurfaceGrab<BackendData>>()));
        pointer == Some(true) || touch == Some(true)
    }

    /// `w` at the group's frame: moved there now, and sized to it unless
    /// a resize is under way (or it was already asked for that size).
    fn join_group(&mut self, w: &WindowElement, frame: Rectangle<i32, Logical>, resizing: bool) {
        let Some(now) = self.space.element_geometry(w) else { return };
        if now == frame {
            return;
        }
        let content = w.inner_size(frame.size);
        let WindowSurface::Wayland(t) = w.0.underlying_surface();
        let asked = t.with_pending_state(|s| s.size);
        if now.size != frame.size && !resizing && asked != Some(content) {
            self.set_frame(w, frame, false);
        } else if now.loc != frame.loc {
            self.space.relocate_element(w, frame.loc);
        }
    }

    /// The group's windows next to each other in the stack, under its
    /// front one, so no other window comes between them and hides tabs.
    /// Windows not placed yet count for nothing here, in the group or
    /// not: one is put where it shows as its first content comes, and
    /// raising the group back over it left a new folder at the group's
    /// back (design review, 2026-12-19).
    fn keep_together(&mut self, g: &[WindowElement]) {
        let order: Vec<WindowElement> = self.space.elements().filter(|w| w.meta().placed.get()).cloned().collect();
        let shown: Vec<&WindowElement> = g.iter().filter(|w| order.contains(w)).collect();
        let Some(front) = shown.last().and_then(|f| order.iter().position(|w| w == *f)) else { return };
        let together = front + 1 >= shown.len() && order[front + 1 - shown.len()..=front].iter().all(|w| g.contains(w));
        if together {
            return;
        }
        // Space only raises to the top: the group, then whatever was in
        // front of it, back over it.
        for w in shown.iter().copied().chain(order[front + 1..].iter().filter(|w| !g.contains(w))) {
            self.space.raise_element(w, false);
        }
    }

    /// The tabs side by side, in their order; while a tab is dragged
    /// along them, it where it is held and the others around the place it
    /// would take, and while one is held over them to be put in, the
    /// others around the place it would go, it in that place
    /// (`tabdrag`).
    pub(super) fn lay_tabs(&mut self, g: &[WindowElement], frame: Rectangle<i32, Logical>) {
        // attach_tabs lays out the whole strip, including the bundle.
        if g.iter().any(WindowElement::has_bundle) {
            return;
        }
        let tabs = in_tab_order(g);
        let (slots, held) = self.drag_slots(&tabs, frame);
        let widths = super::deco::tab_widths(slots.iter());
        for (w, (x, width)) in slots.iter().zip(tab_bar(&widths, frame.size.w)) {
            let mut d = w.decoration();
            d.tab_width = Some(width);
            d.tab_offset = match &held {
                Some((h, at)) if h == w => *at,
                _ => x,
            };
        }
    }

    /// Put `w` in `target`'s group (or a new one with it, if it is in
    /// none), its tab at `index` among the group's (or last), as dropping
    /// its tab there does. It takes the group's frame and is put in front.
    /// False if either can't be grouped, or they are one window.
    pub fn put_in_group(&mut self, w: &WindowElement, target: &WindowElement, index: Option<usize>) -> bool {
        self.auto_settled(w);
        self.auto_settled(target);
        if w == target || !self.groupable(w) || !self.groupable(target) || self.space.element_location(target).is_none() {
            return false;
        }
        self.hand_down(std::slice::from_ref(w));
        let mut mates = self.groups.mates(target);
        mates.retain(|o| o != w);
        let key = match self.group_key(target) {
            Some(k) if !mates.is_empty() || matches!(k, GroupKey::App(_)) => k,
            // On its own, or in a hand-made group with no one else here:
            // a new group of the two.
            _ => {
                let k = GroupKey::Id(new_group_id());
                *target.meta().grouping.borrow_mut() = Grouping::With(k.clone());
                k
            }
        };
        let app = w.app_id();
        *w.meta().grouping.borrow_mut() = if key == GroupKey::App(app.clone()) && self.groups_app(&app) { Grouping::Auto } else { Grouping::With(key) };
        w.meta().put_with.set(Some(target.id()));
        let mut tabs = in_tab_order(if mates.is_empty() { std::slice::from_ref(target) } else { &mates });
        tabs.insert(index.unwrap_or(tabs.len()).min(tabs.len()), w.clone());
        set_tab_order(&tabs);
        let front = mates.last().unwrap_or(target).clone();
        if let Some(mut frame) = self.space.element_geometry(&front) {
            if let Some(size) = size_on_the_way(&front) {
                frame.size = size;
            }
            self.forget_tile(w);
            if self.space.element_location(w).is_some() {
                self.set_frame(w, frame, false);
            }
        }
        w.decoration().rolled = target.decoration().rolled;
        if !self.groups.joining.contains(w) {
            self.groups.joining.push(w.clone());
        }
        self.dissolve_lone();
        self.auto.changed();
        tracing::info!(id = w.id(), with = target.id(), "put in a group");
        true
    }

    /// Take `w` out of its group by hand: on its own from now on, its tab
    /// its own again. False if it is in none.
    pub fn take_out_of_group(&mut self, w: &WindowElement) -> bool {
        self.auto_settled(w);
        if !self.groups.has(w) {
            return false;
        }
        self.hand_down(std::slice::from_ref(w));
        *w.meta().grouping.borrow_mut() = Grouping::Alone;
        self.dissolve_lone();
        self.auto.changed();
        tracing::info!(id = w.id(), "taken out of its group");
        true
    }

    /// Take `w` out of its group, stepped out like a cascade so the group
    /// shows behind it, in front (agents, the tab's menu).
    pub fn ungroup_window(&mut self, w: &WindowElement) -> bool {
        self.auto_settled(w);
        let Some(frame) = self.space.element_geometry(w) else { return false };
        if !self.take_out_of_group(w) {
            return false;
        }
        {
            let mut d = w.decoration();
            // A detached member takes its own keyboard focus immediately.
            d.bundle = None;
            d.tab_width = None;
            d.tab_offset = 0;
        }
        self.forget_tile(w);
        let to = self.reachable(Rectangle::new(frame.loc + Point::from((CASCADE, CASCADE)), frame.size));
        self.set_frame(w, to, false);
        self.focus_window(w);
        true
    }

    /// Move `w`'s tab to `index` among its group's. False if it is in none.
    pub fn move_tab(&mut self, w: &WindowElement, index: usize) -> bool {
        let mates = self.groups.mates(w);
        if mates.is_empty() {
            return false;
        }
        let mut tabs = in_tab_order(&mates);
        tabs.retain(|o| o != w);
        tabs.insert(index.min(tabs.len()), w.clone());
        set_tab_order(&tabs);
        true
    }

    /// All of `app`'s windows grouped (`grouped`), each grouping by itself
    /// again wherever it was (taken out, or put with others by hand), or
    /// each taken out on its own, its group's front window staying where
    /// it is and the others stepped out a cascade's step each, each in
    /// front of the last (so every tab shows, the last focused); and the
    /// app's grouping set to match, saved and told (Deskbar's Group All
    /// Windows and Ungroup All Windows). False if it has no windows.
    pub fn group_app(&mut self, app: &str, grouped: bool) -> bool {
        let windows: Vec<WindowElement> = self.all_windows().into_iter().filter(|w| w.app_id() == app).collect();
        if windows.is_empty() || app.is_empty() {
            return false;
        }
        if self.groups_app(app) != grouped {
            let mut s = self.settings.clone();
            if grouped {
                s.tiling.ungrouped_apps.retain(|a| a != app);
            } else {
                s.tiling.ungrouped_apps.push(app.to_owned());
            }
            self.set_settings(s);
        }
        if grouped {
            for w in &windows {
                *w.meta().grouping.borrow_mut() = Grouping::Auto;
            }
            self.sync_groups();
            tracing::info!(app, windows = windows.len(), "all of an app's windows grouped");
            return true;
        }
        // Each group's tabs in order, the front one staying.
        let mut done: Vec<WindowElement> = Vec::new();
        for w in &windows {
            if done.contains(w) {
                continue;
            }
            let mates = self.groups.mates(w);
            if mates.is_empty() {
                *w.meta().grouping.borrow_mut() = Grouping::Alone;
                done.push(w.clone());
                continue;
            }
            let front = self.space.elements().rev().find(|o| mates.contains(o)).cloned();
            let ours: Vec<WindowElement> = in_tab_order(&mates).into_iter().filter(|o| o.app_id() == app && Some(o) != front.as_ref()).collect();
            let Some(frame) = front.as_ref().and_then(|f| self.space.element_geometry(f)) else { continue };
            for (i, o) in ours.iter().enumerate() {
                if !self.take_out_of_group(o) {
                    continue;
                }
                {
                    let mut d = o.decoration();
                    d.tab_width = None;
                    d.tab_offset = 0;
                }
                self.forget_tile(o);
                let step = CASCADE * (i as i32 + 1);
                let to = self.reachable(Rectangle::new(frame.loc + Point::from((step, step)), frame.size));
                self.set_frame(o, to, false);
                // Each in front of the last, as a cascade: every tab shows.
                self.focus_window(o);
            }
            // The front one alone too, where it is (its app's; one left
            // with others' windows stays with them).
            if let Some(f) = front.filter(|f| f.app_id() == app) {
                if !self.take_out_of_group(&f) {
                    *f.meta().grouping.borrow_mut() = Grouping::Alone;
                }
                done.push(f);
            }
            done.extend(mates);
        }
        self.sync_groups();
        tracing::info!(app, windows = windows.len(), "all of an app's windows taken out of their groups");
        true
    }

    /// Apps whose windows are grouped again (Group Windows turned back
    /// on): their windows taken out by hand go back in too.
    pub fn regroup_apps(&mut self, apps: &[String]) {
        for w in self.all_windows() {
            if apps.contains(&w.app_id()) && *w.meta().grouping.borrow() == Grouping::Alone {
                *w.meta().grouping.borrow_mut() = Grouping::Auto;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_side_by_side_or_shared_alike() {
        // Room for them all: as wide as the widest, each.
        assert_eq!(tab_bar(&[100, 120, 90], 500), [(0, 120), (120, 120), (240, 120)]);
        // One point short of three full tabs, none exceeds the cap.
        assert_eq!(tab_bar(&[240, 90, 120], 719), [(0, 240), (240, 240), (480, 239)]);
        assert_eq!(tab_bar(&[240, 90, 120], 500), [(0, 167), (167, 167), (334, 166)]);
        assert!(tab_bar(&[], 500).is_empty());
    }

    #[test]
    fn a_held_tab_goes_where_its_middle_is() {
        let others = [100, 100, 100];
        // Over the start, the middle, the end of a top with room (each
        // slot as wide as the widest tab).
        assert_eq!(tab_place(&others, 80, 600, 10.0, None), (0, (0, 100)));
        assert_eq!(tab_place(&others, 80, 600, 150.0, None).0, 1);
        assert_eq!(tab_place(&others, 80, 600, 249.0, None), (2, (200, 100)));
        assert_eq!(tab_place(&others, 80, 600, 1000.0, None), (3, (300, 100)));
        // Far to the left of everything: first.
        assert_eq!(tab_place(&others, 80, 600, -500.0, None).0, 0);
        // Into a group that has to share its top: slots alike.
        assert_eq!(tab_place(&[300, 300], 300, 600, 590.0, None), (2, (400, 200)));
        // Into no tabs: the only place.
        assert_eq!(tab_place(&[], 80, 600, 300.0, None), (0, (0, 80)));
    }

    #[test]
    fn a_tie_keeps_the_place_it_has() {
        // Middles at 50 (place 0) and 150 (place 1): 100 is as near both.
        let tabs = [100];
        assert_eq!(tab_place(&tabs, 100, 400, 100.0, Some(1)).0, 1);
        assert_eq!(tab_place(&tabs, 100, 400, 100.0, Some(0)).0, 0);
    }

    /// A window brought to the front of its group waits once to draw,
    /// then shows, however busy it is: drawing, it asks for its next frame
    /// at once, and that is no reason to hold it back again (after an
    /// upgrade, when no window has been the front, a busy Terminal didn't
    /// show for seconds).
    #[test]
    fn a_window_brought_forward_waits_once() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        // Never the front yet (after an upgrade), with something to draw.
        let mut d = crate::shell::deco::Decoration::default();
        assert_eq!(top_turn(&mut d, || true, || false, || true, ms(0)), (true, false), "it waits to draw");
        assert_eq!(top_turn(&mut d, || true, || false, || true, ms(16)), (false, false), "still waiting");
        // It draws (and asks for its next frame as it does).
        assert!(drew_while_fronting(&mut d, false));
        for k in 1..20 {
            assert_eq!(top_turn(&mut d, || true, || false, || true, ms(16 + 16 * k)), (false, true), "shown, frame {k}");
        }
        // Brought from behind again: one wait again.
        d.behind = true;
        assert_eq!(top_turn(&mut d, || true, || false, || true, ms(1000)), (true, false));
        d.behind = false;
        assert!(drew_while_fronting(&mut d, false));
        assert_eq!(top_turn(&mut d, || true, || false, || true, ms(1016)), (false, true));
        // One that never draws shows once the wait runs out.
        let mut quiet = crate::shell::deco::Decoration::default();
        assert_eq!(top_turn(&mut quiet, || true, || false, || true, ms(0)), (true, false));
        assert_eq!(top_turn(&mut quiet, || true, || false, || true, ms(99)), (false, false));
        assert_eq!(top_turn(&mut quiet, || true, || false, || true, ms(100)), (false, true));
        // Alone in its group, or nothing to draw: no wait.
        let mut alone = crate::shell::deco::Decoration::default();
        assert_eq!(top_turn(&mut alone, || true, || false, || false, ms(0)), (false, true));
        let mut idle = crate::shell::deco::Decoration::default();
        assert_eq!(top_turn(&mut idle, || false, || false, || true, ms(0)), (false, true));
        // Not drawn at its group's size yet, asking for no frame: it waits
        // for a commit at that size. One at another size, at 50 ms, moves
        // nothing; at 100 ms from when it came forward it shows, whatever
        // it drew (design review, 2026-12-19, finding 16).
        let mut joining = crate::shell::deco::Decoration::default();
        assert_eq!(top_turn(&mut joining, || false, || true, || true, ms(0)), (true, false), "it waits for its group's size");
        assert!(!drew_while_fronting(&mut joining, false), "a commit at another size ended the wait");
        assert_eq!(top_turn(&mut joining, || true, || true, || true, ms(50)), (false, false), "shown at 50 ms, or its wait begun again");
        assert_eq!(top_turn(&mut joining, || true, || true, || true, ms(100)), (false, true), "still waiting at 100 ms");
        // A commit at its group's size ends the wait.
        let mut sized = crate::shell::deco::Decoration::default();
        assert_eq!(top_turn(&mut sized, || false, || true, || true, ms(0)), (true, false));
        assert!(drew_while_fronting(&mut sized, true));
        assert_eq!(top_turn(&mut sized, || true, || false, || true, ms(16)), (false, true));
    }

    #[test]
    fn groupings_keep_through_a_restart() {
        for g in [Grouping::Auto, Grouping::Alone, Grouping::With(GroupKey::App("olo.terminal".into())), Grouping::With(GroupKey::Id(7))] {
            let text = serde_json::to_string(&g).unwrap();
            assert_eq!(serde_json::from_str::<Grouping>(&text).unwrap(), g, "{text}");
        }
        note_restored(&Grouping::With(GroupKey::Id(500)), 900);
        assert!(new_group_id() > 500);
        assert!(next_tab_order() > 900);
    }
}

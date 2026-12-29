//! `olo_raise_group_v1` (crates/interface/protocols): several windows of
//! one program raised as one act, in the order of their places, when the
//! program says every one of them is there (`done`). Tracker's reveal of
//! files in several folders is the case: the first folder's window in
//! front with the keyboard, each other folder's directly under the one
//! before it, whichever of them were already open and in whatever order
//! the new ones' surfaces came.
//!
//! A window still being made as a place of a group opens without the
//! keyboard, under the window that has it (`held`, from
//! `new_toplevel`), so the keyboard never passes through it: the act
//! gives the keyboard, to its first place's window, when it is raised.
//! Until then app_server gives it none of its own accord either: not as
//! it is put back where it was at its first content
//! (`restore_placement`), nor as the window over it goes. Nor does it
//! give one of its own accord to a window open before the act at any
//! place but the first.
//!
//! A program sends `done` once each new window has its toplevel, which is
//! before the window has drawn. Where it goes is settled at its first
//! content (its saved place, its app's workspace), so the act waits for
//! that (`due`, `raise_due`): it is raised once every window of it has
//! been placed or has gone, in whatever order those happen. A window
//! put away before it drew (minimized, or left on a workspace its display
//! went from) is placed where it is when its content comes, and the
//! raise decides whether it shows (`place_parked`).
//!
//! A program's later request wins: when an act is raised, every group of
//! that program's with a lower order (the order the program asked for
//! them in, which the protocol carries) that hasn't been raised is
//! superseded. It raises nothing, and its windows not placed yet open
//! behind and take no keyboard as they first draw (`superseded`).
//!
//! The global is offered only to Olo's own programs (`is_olo_program`)
//! connected straight to app_server, never through olo-wlproxy and never
//! with a security context (`can_view`), the rule an activation from a
//! program without a token of fresh input meets (`request_activation`).
//! Other programs reach app_server through olo-wlproxy, which passes on
//! only the globals it knows, or, in a session run without the proxy,
//! straight; either way they never see this one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use smithay::reexports::wayland_server::{Client, DataInit, DisplayHandle, New, Resource, backend::ClientId, protocol::wl_surface::WlSurface};
use smithay::utils::IsAlive;
use smithay::wayland::{Dispatch2, GlobalDispatch2, compositor, shell::xdg::XDG_TOPLEVEL_ROLE};
use tracing::info;

use crate::{
    shell::WindowElement,
    state::{AnvilState, Backend, ClientState},
};

/// The protocol's server side, from its XML.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
pub mod protocol {
    use smithay::reexports::wayland_server::{self, protocol::*};
    pub mod __interfaces {
        use smithay::reexports::wayland_server::{backend as wayland_backend, protocol::__interfaces::*};
        wayland_scanner::generate_interfaces!("../interface/protocols/olo-raise-group-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../interface/protocols/olo-raise-group-v1.xml");
}

use protocol::{
    olo_raise_group_manager_v1::{self as manager, OloRaiseGroupManagerV1},
    olo_raise_group_v1::{self as group, OloRaiseGroupV1},
};

/// The most places a group has: a window added at a place past them is
/// left out.
const MOST_PLACES: u32 = 256;
/// The most unfinished groups a client has: waiting for `done`, or done
/// and waiting for their windows to be placed. One it makes past them
/// does nothing.
const MOST_UNFINISHED: usize = 64;

/// Make the global (`AnvilState::init`).
pub fn init<B: Backend + 'static>(dh: &DisplayHandle) {
    dh.create_global::<AnvilState<B>, OloRaiseGroupManagerV1, _>(1, RaiseGroupGlobal);
}

/// The global's data.
pub struct RaiseGroupGlobal;
/// A bound manager's.
pub struct RaiseGroupManager;

/// A group's own: its windows by place.
pub struct RaiseGroup(Mutex<Members>);

struct Members {
    /// Its order among its client's groups (`get_raise_group`).
    order: u32,
    /// Its own number, never given to another group: what a window made
    /// as one of its places is marked with (`WindowMeta::born_in`).
    serial: u64,
    /// The first of its block of tab places (`groups::reserve_tab_orders`):
    /// a window made as its place `p` takes `tab_base + p`, so new folders
    /// of one act that go into a group of tabs together take their tabs
    /// in the act's order, after the tabs there before, whatever order
    /// their windows were made in.
    tab_base: u64,
    /// Each window added, by its place.
    places: BTreeMap<u32, WlSurface>,
    stage: Stage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Taking its windows, till `done`.
    Open,
    /// A later group of its client's was raised: a window added to it
    /// opens behind and takes no keyboard as it first draws, and it
    /// raises nothing.
    Superseded,
    /// Done, destroyed, or made past `MOST_UNFINISHED`: it does nothing.
    Spent,
}

impl RaiseGroup {
    fn new(order: u32, stage: Stage) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        // (Only a group that takes windows needs tab places: a superseded
        // one's new windows take theirs too, `keep_quiet`.)
        let tab_base = if stage == Stage::Spent { 0 } else { crate::shell::groups::reserve_tab_orders(u64::from(MOST_PLACES)) };
        RaiseGroup(Mutex::new(Members { order, serial, tab_base, places: BTreeMap::new(), stage }))
    }

    fn members(&self) -> std::sync::MutexGuard<'_, Members> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// An act done but not raised yet.
#[derive(Debug)]
struct Act {
    client: ClientId,
    order: u32,
    /// Its group's `Members::serial`.
    serial: u64,
    /// Its windows by place, in order.
    places: Vec<(u32, WlSurface)>,
    /// The new ungrouped windows in cascade order. A window that closes
    /// before drawing leaves its step free.
    cascade: Vec<u64>,
}

/// The groups clients have waiting for `done`, the acts done but not
/// raised yet, and the windows of groups superseded, on `AnvilState`.
#[derive(Debug, Default)]
pub struct RaiseGroups {
    waiting: Vec<OloRaiseGroupV1>,
    /// Each act whose `done` came before a new window of it had been
    /// placed, raised once each has been or has gone (`raise_due`).
    due: Vec<Act>,
    /// The windows of superseded groups not placed yet: each opens behind
    /// and takes no keyboard as it first draws. With each, the tab place
    /// its group kept for it (`Members::tab_base`), which a window made
    /// after its group was superseded takes (`superseded_tab`).
    superseded: Vec<(WlSurface, Option<u64>)>,
    /// The window being placed now without the keyboard: one put away
    /// before it drew (`place_parked`), or one released after waiting for
    /// its parent while the keyboard went elsewhere (`place_held`).
    pub(crate) placing: Option<WlSurface>,
    /// How deep app_server is in placement passes (`in_placing_pass`):
    /// while it is in one, a raise asked for is only noted
    /// (`raise_pending`) and made once, as the outermost pass ends.
    pass: u32,
    /// A raise asked for during a pass, made as it ends.
    raise_pending: bool,
    /// The last window placed in this pass of those held for their parent
    /// that comes up with the keyboard (`layout::place_held`), and the
    /// count of keyboard moves then (`AnvilState::keyboard_moves`): given
    /// it once, as the outermost pass ends, if it hasn't moved since. So
    /// of several released together the keyboard goes to the one in
    /// front, never through the others (code review, 2026-12-19, FIX
    /// 3's finding 1).
    pub(crate) held_keyboard: Option<(WindowElement, u64)>,
}

impl RaiseGroups {
    /// Whether `surface` is a window of an act not raised yet that the act
    /// gives the keyboard, if any: one at any place but the first of a
    /// group waiting for `done` or of an act done and due, or the first
    /// if it was made as that place (`born`, its window's
    /// `WindowMeta::born_in`). It opens behind, and app_server gives it
    /// the keyboard of its own accord only once the act is raised. (A
    /// window open before the act at its first place keeps the keyboard
    /// it has, and may be given it: the act gives it the keyboard too.)
    pub fn held(&self, surface: &WlSurface, born: Option<u64>) -> bool {
        let held = |serial: u64, place: u32, s: &WlSurface| s == surface && (place > 0 || born == Some(serial));
        let waiting = self.waiting.iter().filter_map(|g| g.data::<RaiseGroup>()).any(|g| {
            let m = g.members();
            m.stage == Stage::Open && m.places.iter().any(|(place, s)| held(m.serial, *place, s))
        });
        waiting || self.due.iter().any(|act| act.places.iter().any(|(place, s)| held(act.serial, *place, s)))
    }

    /// Whether `surface`'s window opens behind and takes no keyboard as it
    /// first draws: a window of an act not raised yet that the act gives
    /// the keyboard (`held`), a window of a group superseded, or one put
    /// away before it drew being placed.
    pub fn quiet(&self, surface: &WlSurface, born: Option<u64>) -> bool {
        self.placing.as_ref() == Some(surface) || self.is_superseded(surface) || self.held(surface, born)
    }

    /// Whether `surface`'s window is one of a superseded group's, not
    /// placed yet.
    pub fn is_superseded(&self, surface: &WlSurface) -> bool {
        self.superseded.iter().any(|(s, _)| s == surface)
    }

    /// The tab place a superseded group kept for `surface`'s window,
    /// asked as its toplevel is made: its new windows take their tabs in
    /// its order, as an act's do (`born_of`), though it raises nothing.
    pub fn superseded_tab(&self, surface: &WlSurface) -> Option<u64> {
        self.superseded.iter().find(|(s, _)| s == surface).and_then(|(_, tab)| *tab)
    }

    /// The act a window being made now is a place of, if it is one: the
    /// group's serial, and the tab place its window takes
    /// (`Members::tab_base`). Asked as its toplevel is made, which comes
    /// after its add.
    pub fn born_of(&self, surface: &WlSurface) -> Option<(u64, u64)> {
        self.waiting.iter().filter_map(|g| g.data::<RaiseGroup>()).find_map(|g| {
            let m = g.members();
            let place = m.places.iter().find(|(_, s)| *s == surface).map(|(p, _)| *p)?;
            (m.stage == Stage::Open).then_some((m.serial, m.tab_base + u64::from(place)))
        })
    }

    pub(crate) fn cascade_slot(&self, serial: u64, id: u64) -> Option<usize> {
        self.due.iter().find(|act| act.serial == serial)?.cascade.iter().position(|&w| w == id)
    }

    /// Whether an act is waiting for its windows to be placed.
    pub fn any_due(&self) -> bool {
        !self.due.is_empty()
    }

    /// The groups `client` has unfinished: waiting for `done`, or done
    /// and due.
    fn unfinished(&self, client: &ClientId) -> usize {
        let waiting = self.waiting.iter().filter(|g| g.client().is_some_and(|c| c.id() == *client)).count();
        waiting + self.due.iter().filter(|act| act.client == *client).count()
    }
}

impl<B: Backend> AnvilState<B> {
    /// The window of `surface`, mapped, parked or waiting for its
    /// display, if it is an xdg_toplevel's still: else it is left out of
    /// its group.
    fn member(&self, surface: &WlSurface) -> Option<WindowElement> {
        if !surface.is_alive() || compositor::get_role(surface) != Some(XDG_TOPLEVEL_ROLE) {
            return None;
        }
        let find = |list: &[WindowElement]| list.iter().find(|w| w.wl_surface().is_some_and(|s| *s == *surface)).cloned();
        let found = self.window_for_surface(surface).or_else(|| find(&self.parked.0.borrow())).or_else(|| find(&self.waiting_for_display));
        found.or_else(|| find(&self.waiting_for_parent)).filter(|w| w.alive())
    }

    /// Whether `w` is a window of a group waiting for `done` or of an act
    /// done and not raised yet: its raise settles where it shows and what
    /// has the keyboard.
    pub(crate) fn in_act(&self, w: &WindowElement) -> bool {
        let Some(surface) = w.wl_surface() else { return false };
        let groups = &self.raise_groups;
        let waiting = groups.waiting.iter().filter_map(|g| g.data::<RaiseGroup>()).any(|g| {
            let m = g.members();
            m.stage == Stage::Open && m.places.values().any(|s| *s == *surface)
        });
        waiting || groups.due.iter().any(|act| act.places.iter().any(|(_, s)| *s == *surface))
    }

    /// Whether `w` is a window of an act not raised yet that the act
    /// gives the keyboard (`RaiseGroups::held`): app_server's own choices
    /// of a window for the keyboard pass over it.
    pub(crate) fn held(&self, w: &WindowElement) -> bool {
        (!self.raise_groups.due.is_empty() || !self.raise_groups.waiting.is_empty()) && w.wl_surface().is_some_and(|s| self.raise_groups.held(&s, w.meta().born_in.get()))
    }

    /// Whether app_server's own choices of a window for the keyboard (the
    /// window under one that closed, Send to Back, going to a display)
    /// pass over `w`: one an act gives the keyboard (`held`), or a
    /// superseded group's window not placed yet, which shows nothing.
    pub(crate) fn passed_over(&self, w: &WindowElement) -> bool {
        self.held(w) || (!w.meta().placed.get() && !self.raise_groups.superseded.is_empty() && w.wl_surface().is_some_and(|s| self.raise_groups.is_superseded(&s)))
    }

    /// Whether `w` opens behind and takes no keyboard as it first draws
    /// (`RaiseGroups::quiet`).
    pub(crate) fn quiet(&self, w: &WindowElement) -> bool {
        let groups = &self.raise_groups;
        (groups.placing.is_some() || !groups.superseded.is_empty() || !groups.due.is_empty() || !groups.waiting.is_empty()) && w.wl_surface().is_some_and(|s| groups.quiet(&s, w.meta().born_in.get()))
    }

    /// `f` as one placement pass: a raise asked for inside it
    /// (`raise_placed`, `raise_due`) is made once, as the outermost pass
    /// ends, so a pass that places several windows (a group's windows
    /// joining it, held windows released, displays coming back) never
    /// raises an act halfway through. The end is the one place raises are
    /// made from: with the depth still held up, so a raise that places a
    /// window put away (`place_parked`) only asks again, for the next
    /// turn of the same loop.
    pub(crate) fn in_placing_pass<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.raise_groups.pass += 1;
        let r = f(self);
        if self.raise_groups.pass == 1 {
            while std::mem::take(&mut self.raise_groups.raise_pending) {
                self.raise_placed_now();
                self.raise_due_now();
            }
            let coming = self.keyboard_coming().cloned();
            self.raise_groups.held_keyboard = None;
            if let Some(w) = coming
                && self.focused_window().as_ref() != Some(&w)
            {
                info!(window = w.id(), app_id = w.app_id(), "held for its parent, it comes up with the keyboard");
                self.focus_window(&w);
            }
        }
        self.raise_groups.pass -= 1;
        r
    }

    /// The window the placing pass gives the keyboard as it ends
    /// (`RaiseGroups::held_keyboard`), while it still may: the keyboard
    /// not moved since, and it on screen and not minimized.
    pub(crate) fn keyboard_coming(&self) -> Option<&WindowElement> {
        let (w, moves) = self.raise_groups.held_keyboard.as_ref()?;
        (*moves == self.keyboard_moves && w.alive() && !w.meta().minimized.get() && self.space.element_location(w).is_some()).then_some(w)
    }

    /// [`Self::raise_placed_now`] and [`Self::raise_due_now`], once the
    /// placement pass this is in ends, or now in a pass of their own.
    fn ask_raise(&mut self) {
        if self.raise_groups.pass > 0 {
            self.raise_groups.raise_pending = true;
        } else {
            self.in_placing_pass(|state| state.raise_groups.raise_pending = true);
        }
    }

    /// Windows of superseded groups placed now: as the placement pass
    /// ends (`ask_raise`).
    pub(crate) fn raise_placed(&mut self) {
        if !self.raise_groups.superseded.is_empty() {
            self.ask_raise();
        }
    }

    /// Acts whose windows have all been placed raised: as the placement
    /// pass ends (`ask_raise`).
    pub(crate) fn raise_due(&mut self) {
        // (Nearly always none: nothing is looked at.)
        if !self.raise_groups.due.is_empty() {
            self.ask_raise();
        }
    }

    /// Windows of superseded groups placed now (at their first content,
    /// or as their display came back): the keyboard as for any other.
    fn raise_placed_now(&mut self) {
        if self.raise_groups.superseded.is_empty() {
            return;
        }
        let superseded = std::mem::take(&mut self.raise_groups.superseded);
        self.raise_groups.superseded = superseded.into_iter().filter(|(s, _)| s.is_alive() && self.member(s).is_none_or(|w| !w.meta().placed.get())).collect();
    }

    /// Raises each act whose windows have all been placed (at their first
    /// content) or have gone. Asked for at `done`, at a window's first
    /// content, after a window goes, after displays come back, and at a
    /// commit of a window put away before it was placed.
    fn raise_due_now(&mut self) {
        if self.raise_groups.due.is_empty() {
            return;
        }
        // A window of an act put away before it was placed whose content
        // came while it was away: placed now (its commit then placed
        // nothing, and it may have no later one).
        let surfaces: Vec<WlSurface> = self.raise_groups.due.iter().flat_map(|act| act.places.iter().map(|(_, s)| s.clone())).collect();
        for surface in surfaces {
            let away = self.parked.0.borrow().iter().find(|w| w.wl_surface().is_some_and(|s| *s == surface)).cloned();
            if let Some(w) = away.filter(|w| !w.meta().placed.get() && crate::shell::surface_initial_mapped(&surface)) {
                self.place_parked(&w, &surface);
            }
        }
        // Not yet: a window not placed, wherever it is.
        let waits = |state: &Self, s: &WlSurface| state.member(s).is_some_and(|w| !w.meta().placed.get() && !w.meta().pip.get());
        let mut raised = false;
        while let Some(i) = self.raise_groups.due.iter().position(|act| !act.places.iter().any(|(_, s)| waits(self, s))) {
            let act = self.raise_groups.due.remove(i);
            self.acts_changed();
            let windows = act.places.iter().filter_map(|(_, s)| self.member(s)).collect();
            if self.raise_together(windows) {
                raised = true;
                let client = act.places.iter().find_map(|(_, s)| s.client());
                self.supersede(client, act.order);
            }
        }
        // Its windows into their groups of tabs now, with their alerts and
        // dialogs over them, not at the next turn: one the act brought
        // back from minimized, or to a workspace now shown, is first
        // shown where its group is, never where it was on its own
        // (design review, 2026-12-19, FIX 2 point 4).
        if raised {
            self.sync_groups();
        }
    }

    /// Every group of `client`'s of an order lower than `order` not raised
    /// yet superseded, an act of `order` having been raised (the
    /// program's later request wins). It raises nothing, now or later,
    /// and its windows not placed yet take no keyboard as they first
    /// draw. A group of `client`'s made later of an order no higher is
    /// superseded from the start (`GetRaiseGroup`).
    fn supersede(&mut self, client: Option<Client>, order: u32) {
        let Some(client) = client else { return };
        if let Some(c) = client.get_data::<ClientState>() {
            let mut raised = c.raised.lock().unwrap_or_else(|e| e.into_inner());
            *raised = Some(raised.map_or(order, |r| r.max(order)));
        }
        self.supersede_waiters(Some((client.id(), order)));
    }

    /// A newer group cancels earlier requests on its own connection.
    /// An explicit window or workspace choice cancels every request that
    /// has reached the server, including those still collecting windows.
    pub(crate) fn supersede_waiters(&mut self, winner: Option<(ClientId, u32)>) {
        if self.raise_groups.due.is_empty() && self.raise_groups.waiting.is_empty() {
            return;
        }
        let earlier = |client: &ClientId, order: u32| winner.as_ref().is_none_or(|(id, since)| client == id && order < *since);
        let mut quiet = Vec::new();
        self.raise_groups.due.retain(|act| {
            let superseded = earlier(&act.client, act.order);
            if superseded {
                // (Each made already: it has its tab.)
                quiet.extend(act.places.iter().map(|(_, s)| (s.clone(), None)));
            }
            !superseded
        });
        self.raise_groups.waiting.retain(|g| {
            let Some(group) = g.data::<RaiseGroup>() else { return false };
            let Some(client) = g.client() else { return false };
            let mut m = group.members();
            if !earlier(&client.id(), m.order) {
                return true;
            }
            m.stage = Stage::Superseded;
            let base = m.tab_base;
            quiet.extend(std::mem::take(&mut m.places).into_iter().map(|(place, s)| (s, Some(base + u64::from(place)))));
            false
        });
        self.acts_changed();
        for (surface, tab) in quiet {
            self.keep_quiet(surface, tab);
        }
    }

    /// What an act waits for changed: a window joined an act or left one
    /// (displaced from its place, superseded, its group gone or raised),
    /// or a window was held for its parent or no longer is. Each window
    /// put away before it was placed is told again at the next turn
    /// whether it is out of sight (`AnvilState::may_suspend`): told so
    /// while an act waits for it, it would never draw, and the act wait
    /// for good; no longer waited for, it is told again. (A turn sends a
    /// window nothing when what it is told hasn't changed.)
    pub(crate) fn acts_changed(&mut self) {
        if self.parked.0.borrow().iter().any(|w| !w.meta().placed.get()) {
            self.sight_changed = true;
        }
    }

    /// The windows, by id, that held windows of an act wait for
    /// (`layout::hold_for_parent`), none of them placed yet: each one's
    /// parent, and the parent of a held window it waits for. Told it is
    /// out of sight, such a window would draw nothing, and the act wait
    /// for it. Worked out once for a look at every window put away
    /// (`AnvilState::may_suspend`): one walk up from each held window,
    /// ending at a window placed or one already walked through.
    pub(crate) fn wanted_by_acts(&self) -> HashSet<u64> {
        use smithay::reexports::wayland_server::Resource;
        let mut wanted = HashSet::new();
        if self.waiting_for_parent.is_empty() || (self.raise_groups.due.is_empty() && self.raise_groups.waiting.is_empty()) || !self.parked.0.borrow().iter().any(|w| !w.meta().placed.get()) {
            return wanted;
        }
        let parked = self.parked.0.borrow();
        let windows = self.space.elements().chain(parked.iter()).chain(self.waiting_for_display.iter()).chain(self.waiting_for_parent.iter()).filter(|w| w.alive());
        #[allow(clippy::mutable_key_type)]
        let by_surface: HashMap<_, &WindowElement> = windows.filter_map(|w| Some((w.wl_surface()?.id(), w))).collect();
        let parent_of = |w: &WindowElement| w.0.toplevel().and_then(|t| t.parent()).filter(|p| p.alive()).and_then(|p| by_surface.get(&p.id()).copied());
        for held in self.waiting_for_parent.iter().filter(|h| h.alive() && self.in_act(h)) {
            let mut at = parent_of(held);
            while let Some(p) = at {
                if p.meta().placed.get() || !wanted.insert(p.id()) {
                    break;
                }
                at = parent_of(p);
            }
        }
        wanted
    }

    /// `surface`, a window of a group superseded, opens behind and takes no
    /// keyboard as it first draws: unless it has been placed already.
    /// `tab`: the place its group kept for its tab, which it takes if its
    /// toplevel is made after this (`superseded_tab`). A window made
    /// already keeps the tab it has.
    pub(crate) fn keep_quiet(&mut self, surface: WlSurface, tab: Option<u64>) {
        if !surface.is_alive() || self.member(&surface).is_some_and(|w| w.meta().placed.get()) {
            return;
        }
        self.raise_groups.superseded.retain(|(s, _)| s.is_alive());
        match self.raise_groups.superseded.iter_mut().find(|(s, _)| *s == surface) {
            Some((_, kept)) => *kept = tab.or(*kept),
            None => self.raise_groups.superseded.push((surface, tab)),
        }
    }

    /// `w`, a window of an act put away before it was placed (minimized,
    /// or left on a workspace its display went from) whose content came
    /// meanwhile, placed now as it would have been then: where it goes
    /// (its saved place, its app's workspace) is settled, and it is put
    /// away again as it was unless that took it elsewhere. Whether it
    /// shows is the act's raise's to decide.
    pub(crate) fn place_parked(&mut self, w: &WindowElement, surface: &WlSurface) {
        self.in_placing_pass(|state| state.place_parked_now(w, surface));
    }

    fn place_parked_now(&mut self, w: &WindowElement, surface: &WlSurface) {
        let minimized = w.meta().minimized.get();
        let away_on = w.meta().workspace.get();
        let launched = w.meta().launch_place.borrow().is_some();
        self.parked.0.borrow_mut().retain(|p| p != w);
        self.space.map_element(w.clone(), w.meta().saved_location.get(), false);
        self.raise_groups.placing = Some(surface.clone());
        self.place_first_content(surface, w);
        self.raise_groups.placing = None;
        self.check_window_names();
        self.raise_placed();
        // (Its placing took it to another workspace, minimized it, or held
        // it for its parent; one naming a parent is where its parent's
        // workspace takes it, `go_with`, but stays minimized if it was:
        // `place_held` does the same for one held.)
        if self.space.element_location(w).is_some() {
            match self.parent_window(w) {
                None => self.put_back_away(w, minimized, away_on, launched),
                Some(parent) if minimized => self.put_back_minimized(w, Some(&parent)),
                Some(_) => {}
            }
        }
        // Its own windows follow it from where it ended.
        self.recentre_children(surface);
    }

    /// [`Self::place_parked`]'s end: `w`, placed, put away again as it was
    /// (`minimized`, on `away_on`) unless its placing chose where it goes.
    fn put_back_away(&mut self, w: &WindowElement, minimized: bool, away_on: Option<u32>, launched: bool) {
        // Its own workspace, unless its placing chose the one showing
        // (its saved place, where it was launched, its app's workspace) on
        // the display it put it on.
        let showing = self.display_of(w).map(|o| self.showing(&o));
        let chose = launched || w.meta().put_back.get() || self.settings.tiling.app_workspace(&w.app_id()).is_some();
        let home = if chose { showing } else { away_on.or(showing) };
        if minimized || home != showing {
            self.park(w);
            w.meta().workspace.set(home);
            w.meta().minimized.set(minimized);
        } else if let Some(front) = self.focused_window().or_else(|| self.focused_bundle()).filter(|f| f != w) {
            // (Shown where it goes, behind the window with the keyboard,
            // as a window opened behind is.)
            self.stack_under(w, &front);
        }
    }

    /// `w`, minimized before it was placed and just placed, put away
    /// minimized again: on its parent's workspace and display if it has
    /// a parent, else on the one it is on. Only Restore shows it.
    pub(crate) fn put_back_minimized(&mut self, w: &WindowElement, parent: Option<&WindowElement>) {
        let (ws, display) = match parent {
            Some(p) => (self.workspace_of(p), self.display_of(p)),
            None => (self.workspace_of(w), self.display_of(w)),
        };
        if self.space.element_location(w).is_some() {
            self.park(w);
        }
        w.meta().workspace.set(Some(ws));
        *w.meta().parked_on.borrow_mut() = display.map(|o| o.name());
        w.meta().minimized.set(true);
    }

    /// `windows`, in their order: the first restored with the keyboard,
    /// as an activation does it, and each other directly under the one
    /// before it, without the keyboard. Picture in picture is left out:
    /// it stays over the rest and is never given the keyboard, as
    /// `request_activation` leaves it. Whether there was a window to
    /// raise.
    fn raise_together(&mut self, windows: Vec<WindowElement>) -> bool {
        let mut windows = windows.into_iter().filter(|w| !w.meta().pip.get());
        let Some(front) = windows.next() else { return false };
        info!(front = front.id(), app_id = front.app_id(), "raising windows as one act");
        // A folder on every workspace can follow another folder to
        // Tracker's workspace. Give the keyboard straight to the front
        // folder, without first activating a window on the way.
        if front.meta().all_workspaces.get()
            && let Some(workspace) = self.settings.tiling.app_workspace(&front.app_id())
        {
            let target = workspace.min(self.settings.workspace_count.max(1) - 1);
            let hidden = windows.clone().find(|w| !w.meta().all_workspaces.get() && w.app_id() == front.app_id() && !self.shows(w) && self.workspace_of(w) == target);
            if let Some(display) = hidden.and_then(|w| self.display_of(&w)) {
                self.switch_workspace_quietly(&display, target);
            }
        }
        self.restore(&front);
        // A stack of tabs keeps the first of the act shown in it as its
        // own (Next Tab goes on from there), whichever others of the act
        // came out of it after.
        let mut chosen: Vec<(u64, u64)> = self.bundles.of(front.id()).map(|b| (b.id(), front.id())).into_iter().collect();
        let mut above = front;
        for w in windows {
            if w != above && self.bring_under(&w, &above, &mut chosen) {
                above = w;
            }
        }
        // Each window kept over others back over them, once they are all
        // in place: one kept on top among them goes over the first,
        // and the others stay in order under it.
        self.keep_over();
        true
    }

    /// `w` shown directly under `above`, without the keyboard: from
    /// minimized too, never from a workspace its display isn't showing.
    /// Whether it is there now. `chosen` holds, for each stack of tabs,
    /// the act's window it shows.
    fn bring_under(&mut self, w: &WindowElement, above: &WindowElement, chosen: &mut Vec<(u64, u64)>) -> bool {
        if !self.shows(w) {
            return false;
        }
        // (As `restore` brings a window back, without the keyboard: out of
        // a hidden stack of tabs, then unparked.)
        if self.twitch.is_none() {
            let stack = self.bundles.of(w.id()).map(|b| b.id());
            self.expose_bundle_window(w);
            match stack.map(|b| (b, chosen.iter().find(|(c, _)| *c == b).map(|(_, first)| *first))) {
                Some((_, Some(first))) => self.bundles.reveal(first),
                Some((b, None)) => chosen.push((b, w.id())),
                None => {}
            }
        }
        if self.parked.0.borrow().contains(w) {
            self.unpark(w);
        }
        if self.space.element_location(w).is_none() || self.space.element_location(above).is_none() {
            return false;
        }
        self.place_under(w, above);
        true
    }

    /// `w` directly under `above` in the stacking, then each window kept
    /// over others back over it, as `focus_window` keeps them.
    pub(crate) fn stack_under(&mut self, w: &WindowElement, above: &WindowElement) {
        self.place_under(w, above);
        self.keep_over();
    }

    /// `w` directly under `above` in the stacking, and nothing else.
    fn place_under(&mut self, w: &WindowElement, above: &WindowElement) {
        let order: Vec<WindowElement> = self.space.elements().filter(|e| *e != w).cloned().collect();
        match order.iter().position(|e| e == above) {
            Some(0) => self.space.lower_element(w),
            Some(i) => self.space.raise_element_above(w, &order[i - 1], false),
            None => {}
        }
    }

    /// Alerts, children, windows kept on top and picture in picture back
    /// over the windows they are kept over, as `focus_window` keeps them.
    fn keep_over(&mut self) {
        self.keep_alerts_above();
        self.keep_alerts_over_focus();
        self.keep_children_above();
    }
}

impl<B: Backend + 'static> GlobalDispatch2<OloRaiseGroupManagerV1, AnvilState<B>> for RaiseGroupGlobal {
    fn bind(&self, _state: &mut AnvilState<B>, _dh: &DisplayHandle, _client: &Client, resource: New<OloRaiseGroupManagerV1>, data_init: &mut DataInit<'_, AnvilState<B>>) {
        data_init.init(resource, RaiseGroupManager);
    }

    /// Only one of Olo's own programs connected straight to app_server:
    /// never through olo-wlproxy, never with a security context.
    fn can_view(&self, client: &Client) -> bool {
        client.get_data::<ClientState>().is_some_and(|c| c.ours.load(std::sync::atomic::Ordering::Relaxed) && !c.proxied && c.security_context.is_none())
    }
}

impl<B: Backend + 'static> Dispatch2<OloRaiseGroupManagerV1, AnvilState<B>> for RaiseGroupManager {
    fn request(&self, state: &mut AnvilState<B>, client: &Client, _resource: &OloRaiseGroupManagerV1, request: manager::Request, _dh: &DisplayHandle, data_init: &mut DataInit<'_, AnvilState<B>>) {
        match request {
            manager::Request::GetRaiseGroup { id, order } => {
                // A group the program asked for before one of its raised,
                // reaching app_server only now.
                let raised = client.get_data::<ClientState>().and_then(|c| *c.raised.lock().unwrap_or_else(|e| e.into_inner()));
                if raised.is_some_and(|r| order <= r) {
                    info!(order, "a raise group asked for before one raised: superseded");
                    data_init.init(id, RaiseGroup::new(order, Stage::Superseded));
                    return;
                }
                state.raise_groups.waiting.retain(|g| g.is_alive());
                state.raise_groups.due.retain(|act| act.places.iter().any(|(_, s)| s.is_alive()));
                let theirs = state.raise_groups.unfinished(&client.id());
                if theirs >= MOST_UNFINISHED {
                    info!(groups = theirs, "a program has too many raise groups unfinished: this one does nothing");
                    data_init.init(id, RaiseGroup::new(order, Stage::Spent));
                    return;
                }
                let group = data_init.init(id, RaiseGroup::new(order, Stage::Open));
                state.raise_groups.waiting.push(group);
            }
            manager::Request::Destroy => {}
        }
    }
}

impl<B: Backend + 'static> Dispatch2<OloRaiseGroupV1, AnvilState<B>> for RaiseGroup {
    fn request(&self, state: &mut AnvilState<B>, client: &Client, resource: &OloRaiseGroupV1, request: group::Request, _dh: &DisplayHandle, _data_init: &mut DataInit<'_, AnvilState<B>>) {
        match request {
            group::Request::Add { surface, place } => {
                // (Past the last place: left out, whatever the group.)
                if place >= MOST_PLACES {
                    return;
                }
                let mut m = self.members();
                match m.stage {
                    Stage::Open => {
                        m.places.retain(|_, s| *s != surface);
                        m.places.insert(place, surface.clone());
                        drop(m);
                        // (And the window it displaced, if any.)
                        state.acts_changed();
                    }
                    Stage::Superseded => {
                        let tab = m.tab_base + u64::from(place);
                        drop(m);
                        state.keep_quiet(surface, Some(tab));
                    }
                    Stage::Spent => {}
                }
            }
            group::Request::Done => {
                let (order, serial, mut places) = {
                    let mut m = self.members();
                    if std::mem::replace(&mut m.stage, Stage::Spent) != Stage::Open {
                        return;
                    }
                    (m.order, m.serial, std::mem::take(&mut m.places).into_iter().collect::<Vec<_>>())
                };
                let gone = resource.id();
                state.raise_groups.waiting.retain(|g| g.id() != gone);
                // (A surface with no toplevel by now is left out.)
                places.retain(|(_, s)| state.member(s).is_some());
                // Only now do we know every place. Reserve the first
                // free step for the back window, even if it draws last.
                let mut cascade = Vec::new();
                if state.settings.tiling.new_window_place() == olo_protocol::NewWindowPlace::Cascade {
                    for (_, surface) in places.iter().rev() {
                        if let Some(window) = state.member(surface)
                            && state.reserve_ungrouped_step(&window, serial, cascade.len())
                        {
                            cascade.push(window.id());
                        }
                    }
                }
                state.raise_groups.due.push(Act { client: client.id(), order, serial, places, cascade });
                state.raise_due();
            }
            group::Request::Destroy => {}
        }
    }

    fn destroyed(&self, state: &mut AnvilState<B>, _client: ClientId, resource: &OloRaiseGroupV1) {
        let left: Vec<WlSurface> = {
            let mut m = self.members();
            let open = std::mem::replace(&mut m.stage, Stage::Spent) == Stage::Open;
            if open { std::mem::take(&mut m.places).into_values().collect() } else { Vec::new() }
        };
        let gone = resource.id();
        state.raise_groups.waiting.retain(|g| g.id() != gone && g.is_alive());
        if !left.is_empty() {
            state.acts_changed();
        }
    }
}

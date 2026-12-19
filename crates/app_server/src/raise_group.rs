//! `olo_raise_group_v1` (crates/interface/protocols): several windows of
//! one program raised as one act, in the order of their places, when the
//! program says every one of them is there (`done`). Tracker's reveal of
//! files in several folders is the case: the first folder's window in
//! front with the keyboard, each other folder's directly under the one
//! before it, whichever of them were already open and in whatever order
//! the new ones' surfaces came.
//!
//! A window of a group at any place but the first that is still being
//! made opens without the keyboard, under the window that has it
//! (`held`, from `new_toplevel`), so the keyboard never passes through
//! it. Until the act is raised, app_server gives it none of its own
//! accord either: not as it is put back where it was at its first
//! content (`restore_placement`), nor as the window over it goes.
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

use std::collections::BTreeMap;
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
        RaiseGroup(Mutex::new(Members { order, places: BTreeMap::new(), stage }))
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
    /// Its windows by place, in order.
    places: Vec<(u32, WlSurface)>,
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
    /// and takes no keyboard as it first draws.
    superseded: Vec<WlSurface>,
    /// The window put away before it drew being placed now
    /// (`place_parked`): it takes no keyboard.
    placing: Option<WlSurface>,
}

impl RaiseGroups {
    /// Whether `surface` is a later window of an act not raised yet: one
    /// at any place but the first of a group waiting for `done` or of an
    /// act done and due. It opens behind, and app_server gives it the
    /// keyboard of its own accord only once the act is raised.
    pub fn held(&self, surface: &WlSurface) -> bool {
        let waiting = self.waiting.iter().filter_map(|g| g.data::<RaiseGroup>()).any(|g| {
            let m = g.members();
            m.stage == Stage::Open && m.places.iter().any(|(place, s)| *place > 0 && s == surface)
        });
        waiting || self.due.iter().any(|act| act.places.iter().any(|(place, s)| *place > 0 && s == surface))
    }

    /// Whether `surface`'s window opens behind and takes no keyboard as it
    /// first draws: a later window of an act not raised yet, a window of
    /// a group superseded, or one put away before it drew being placed.
    pub fn quiet(&self, surface: &WlSurface) -> bool {
        self.placing.as_ref() == Some(surface) || self.superseded.contains(surface) || self.held(surface)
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
        self.window_for_surface(surface).or_else(|| find(&self.parked.0.borrow())).or_else(|| find(&self.waiting_for_display)).filter(|w| w.alive())
    }

    /// Whether `w` is a later window of an act not raised yet
    /// (`RaiseGroups::held`): app_server's own choices of a window for
    /// the keyboard pass over it.
    pub(crate) fn held(&self, w: &WindowElement) -> bool {
        (!self.raise_groups.due.is_empty() || !self.raise_groups.waiting.is_empty()) && w.wl_surface().is_some_and(|s| self.raise_groups.held(&s))
    }

    /// Whether `w` opens behind and takes no keyboard as it first draws
    /// (`RaiseGroups::quiet`).
    pub(crate) fn quiet(&self, w: &WindowElement) -> bool {
        let groups = &self.raise_groups;
        (groups.placing.is_some() || !groups.superseded.is_empty() || !groups.due.is_empty() || !groups.waiting.is_empty()) && w.wl_surface().is_some_and(|s| groups.quiet(&s))
    }

    /// Windows of superseded groups placed now (at their first content,
    /// or as their display came back): the keyboard as for any other.
    pub(crate) fn raise_placed(&mut self) {
        if self.raise_groups.superseded.is_empty() {
            return;
        }
        let superseded = std::mem::take(&mut self.raise_groups.superseded);
        self.raise_groups.superseded = superseded.into_iter().filter(|s| s.is_alive() && self.member(s).is_none_or(|w| !w.meta().placed.get())).collect();
    }

    /// Raises each act whose windows have all been placed (at their first
    /// content) or have gone. Called at `done`, at a window's first
    /// content, after a window goes, after displays come back, and at a
    /// commit of a window put away before it was placed.
    pub(crate) fn raise_due(&mut self) {
        // (Nearly always none: nothing is looked at.)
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
        while let Some(i) = self.raise_groups.due.iter().position(|act| !act.places.iter().any(|(_, s)| waits(self, s))) {
            let act = self.raise_groups.due.remove(i);
            let windows = act.places.iter().filter_map(|(_, s)| self.member(s)).collect();
            if self.raise_together(windows) {
                let client = act.places.iter().find_map(|(_, s)| s.client());
                self.supersede(client, act.order);
            }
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
        let id = client.id();
        let mut quiet = Vec::new();
        self.raise_groups.due.retain(|act| {
            let earlier = act.client == id && act.order < order;
            if earlier {
                quiet.extend(act.places.iter().map(|(_, s)| s.clone()));
            }
            !earlier
        });
        self.raise_groups.waiting.retain(|g| {
            let Some(group) = g.data::<RaiseGroup>() else { return false };
            if !g.client().is_some_and(|c| c.id() == id) {
                return true;
            }
            let mut m = group.members();
            if m.order >= order {
                return true;
            }
            m.stage = Stage::Superseded;
            quiet.extend(std::mem::take(&mut m.places).into_values());
            false
        });
        for surface in quiet {
            self.keep_quiet(surface);
        }
    }

    /// `surface`, a window of a group superseded, opens behind and takes no
    /// keyboard as it first draws: unless it has been placed already.
    fn keep_quiet(&mut self, surface: WlSurface) {
        if !surface.is_alive() || self.member(&surface).is_some_and(|w| w.meta().placed.get()) {
            return;
        }
        self.raise_groups.superseded.retain(|s| s.is_alive());
        if !self.raise_groups.superseded.contains(&surface) {
            self.raise_groups.superseded.push(surface);
        }
    }

    /// `w`, a window of an act put away before it was placed (minimized,
    /// or left on a workspace its display went from) whose content came
    /// meanwhile, placed now as it would have been then: where it goes
    /// (its saved place, its app's workspace) is settled, and it is put
    /// away again as it was unless that took it elsewhere. Whether it
    /// shows is the act's raise's to decide.
    fn place_parked(&mut self, w: &WindowElement, surface: &WlSurface) {
        let minimized = w.meta().minimized.get();
        let away_on = w.meta().workspace.get();
        let launched = w.meta().launch_place.borrow().is_some();
        self.parked.0.borrow_mut().retain(|p| p != w);
        self.space.map_element(w.clone(), w.meta().saved_location.get(), false);
        self.raise_groups.placing = Some(surface.clone());
        self.place_first_content(surface, w);
        self.raise_groups.placing = None;
        self.check_window_names();
        self.recentre_children(surface);
        self.raise_placed();
        if self.space.element_location(w).is_none() {
            // (Its placing took it to another workspace, or minimized it.)
            return;
        }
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
                        m.places.insert(place, surface);
                    }
                    Stage::Superseded => {
                        drop(m);
                        state.keep_quiet(surface);
                    }
                    Stage::Spent => {}
                }
            }
            group::Request::Done => {
                let (order, mut places) = {
                    let mut m = self.members();
                    if std::mem::replace(&mut m.stage, Stage::Spent) != Stage::Open {
                        return;
                    }
                    (m.order, std::mem::take(&mut m.places).into_iter().collect::<Vec<_>>())
                };
                let gone = resource.id();
                state.raise_groups.waiting.retain(|g| g.id() != gone);
                // (A surface with no toplevel by now is left out.)
                places.retain(|(_, s)| state.member(s).is_some());
                state.raise_groups.due.push(Act { client: client.id(), order, places });
                state.raise_due();
            }
            group::Request::Destroy => {}
        }
    }

    fn destroyed(&self, state: &mut AnvilState<B>, _client: ClientId, resource: &OloRaiseGroupV1) {
        self.members().stage = Stage::Spent;
        let gone = resource.id();
        state.raise_groups.waiting.retain(|g| g.id() != gone && g.is_alive());
    }
}

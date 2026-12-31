//! Several of the program's windows raised as one act
//! (olo-raise-group-v1, app_server's raise_group.rs).

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::{WindowHandle, display::display};

/// The most places a group has, as app_server keeps them: a window at a
/// later place isn't in the group.
const MOST_PLACES: u32 = 256;

/// Several of the program's windows brought up as one act, once every
/// one of them is there: the first named in front with the keyboard,
/// each other directly under the one named before it, without the
/// keyboard (Tracker showing files in several folders, a window for
/// each folder). A window about to open takes the next place with
/// [`place`](Self::place), given to its
/// [`WindowSpec::raise_group`](crate::WindowSpec::raise_group), and opens
/// behind, without the keyboard, till the act comes up (the first then
/// takes it); an open window takes the next place with
/// [`add`](Self::add). Dropping the group says every window is
/// named. A group has at most 256 places: a window named after them
/// opens, or stays, as it would without the group. The program's later
/// group wins: once it is raised, a group made before it that hasn't
/// been raised raises nothing. Without app_server's protocol for it (one
/// from before it, or a program that isn't one of Olo's own), each open
/// window asks for an ordinary activation, and not every one of them may
/// come forward.
pub struct RaiseGroup {
    group: Arc<Group>,
    places: u32,
}

/// What a group's places share.
#[derive(Debug)]
struct Group {
    id: u64,
    kept: Mutex<Kept>,
}

/// What a group keeps while none of its places has reached the display
/// thread, so nothing asks for the display before the program runs: told
/// there once one does (`RaisePlace::take`).
#[derive(Debug, Default)]
struct Kept {
    reached: bool,
    /// How many places it has, once it was dropped.
    count: Option<u32>,
    /// The places given up.
    skipped: Vec<u32>,
}

/// What a group kept before its first place reached the display thread,
/// for the display thread to tell its client.
#[derive(Debug, Default)]
pub(crate) struct Told {
    pub(crate) count: Option<u32>,
    pub(crate) skipped: Vec<u32>,
}

/// One window's place in a [`RaiseGroup`]: 0 is the front. Copies of it
/// are one place, taken by the first window that opens with it; dropped
/// untaken, the group goes on without it.
#[derive(Clone, Debug)]
pub struct RaisePlace(Arc<Ticket>);

impl RaisePlace {
    /// Whether it came after the group's last place: its window opens,
    /// or stays, as it would without the group.
    pub fn is_past_last(&self) -> bool {
        self.0.at.place >= MOST_PLACES
    }
}

/// A place held for a window: given up when dropped untaken.
#[derive(Debug)]
struct Ticket {
    at: RaiseAt,
    taken: AtomicBool,
    group: Arc<Group>,
}

/// A place as the display thread uses it, once taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RaiseAt {
    pub(crate) group: u64,
    pub(crate) place: u32,
}

impl RaiseAt {
    /// The group's order among the program's groups, as app_server is
    /// told it: the order they were made in (wrapping after 2³² groups).
    pub(crate) fn order(&self) -> u32 {
        self.group as u32
    }
}

impl RaisePlace {
    /// The place, for the one window that takes it on the display
    /// thread, with what its group kept if this is the first of its
    /// places to reach it: None once taken, or for a window named past a
    /// group's last place. That window then settles it (opened or not,
    /// `WaylandClient::open_window`; raised or not, `RaiseGroup::add`).
    pub(crate) fn take(&self) -> Option<(RaiseAt, Told)> {
        if self.0.taken.swap(true, Ordering::AcqRel) {
            return None;
        }
        let mut kept = self.0.group.kept.lock().unwrap_or_else(|e| e.into_inner());
        let told = if std::mem::replace(&mut kept.reached, true) { Told::default() } else { Told { count: kept.count.take(), skipped: std::mem::take(&mut kept.skipped) } };
        Some((self.0.at, told))
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if *self.taken.get_mut() {
            return;
        }
        let at = self.at;
        let mut kept = self.group.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.reached {
            drop(kept);
            display().post(move |on| on.raise_group_skip(at));
        } else {
            kept.skipped.push(at.place);
        }
    }
}

impl RaiseGroup {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let group = Group { id: NEXT.fetch_add(1, Ordering::Relaxed), kept: Mutex::default() };
        RaiseGroup { group: Arc::new(group), places: 0 }
    }

    /// The next place, for a window about to open.
    pub fn place(&mut self) -> RaisePlace {
        let at = RaiseAt { group: self.group.id, place: self.places };
        // (Past the last place: taken already, so never settled.)
        let past = self.places >= MOST_PLACES;
        if !past {
            self.places += 1;
        }
        RaisePlace(Arc::new(Ticket { at, taken: AtomicBool::new(past), group: self.group.clone() }))
    }

    /// Whether every place is given out: a window named now opens, or
    /// stays, as it would without the group, so a program that wants such
    /// a window raised raises it as it would without one.
    pub fn is_full(&self) -> bool {
        self.places >= MOST_PLACES
    }

    /// `window`, already open, at the next place. It is added on its own
    /// looper, so after the window's opening has reached the display
    /// thread, even when it was opened just now. (One closed meanwhile
    /// is left out.)
    pub fn add<V: crate::View>(&mut self, window: &WindowHandle<V>) {
        self.place().add(window);
    }
}

impl RaisePlace {
    /// Give an open window this reserved place, as [`RaiseGroup::add`]
    /// does for the next place. The reservation can only be taken once.
    pub fn add<V: crate::View>(self, window: &WindowHandle<V>) {
        let (place, id) = (self, window.id());
        window.with(move |_| {
            display().post(move |on| {
                let Some((at, told)) = place.take() else { return };
                on.raise_group_told(at, told);
                let raised = on.stage(id).and_then(|stage| stage.with_window(|w| w.raise_with(at))).unwrap_or(false);
                if !raised {
                    on.raise_group_skip(at);
                }
            });
        });
    }
}

impl RaiseGroup {
    /// `alerts`, open already (front first, each over the one after it),
    /// each at the place given with it (taken from its group beforehand,
    /// [`place`](Self::place)), and the last of them given `parent` as its
    /// parent if `still()` says so then: one step on the display thread,
    /// after `parent`'s opening has reached it (sent through `parent`'s
    /// looper, as [`add`](Self::add) is). app_server reads every alert's
    /// add, then the new parent, then (if these were the group's last
    /// places) the group's `done`, so the change of parent is the act's.
    /// The parent is given only to a window that closes with its parent
    /// (`WindowSpec::closes_with_parent`) and isn't closing already, and
    /// only if `parent` is still open then; the alerts are added all the
    /// same, even if `parent`'s looper never runs the step (gone). Without
    /// `parent`, they are only added. `then` runs on the display thread
    /// once the step is done, whichever way, told whether the parent was
    /// given.
    pub fn add_chain_over<A: crate::View, P: crate::View>(
        alerts: Vec<(RaisePlace, WindowHandle<A>)>,
        parent: Option<&WindowHandle<P>>,
        still: impl FnOnce() -> bool + Send + 'static,
        then: impl FnOnce(bool) + Send + 'static,
    ) {
        let (bottom, parent_id) = (alerts.last().map(|(_, a)| a.id()), parent.map(WindowHandle::id));
        let places: Vec<(RaisePlace, crate::WindowId)> = alerts.into_iter().map(|(place, a)| (place, a.id())).collect();
        let step = ChainStep(Some(Box::new(move |on: &mut crate::display::OnDisplay, parent_there: bool| {
            let (mut added, mut given) = (Vec::new(), false);
            for (place, id) in places {
                let Some((at, told)) = place.take() else { continue };
                on.raise_group_told(at, told);
                let ok = on.stage(id).and_then(|stage| stage.with_window(|w| w.raise_add(at))).unwrap_or(false);
                added.push((at, ok));
            }
            if parent_there
                && let (Some(bottom), Some(parent)) = (bottom, parent_id)
                && still()
            {
                given = on.give_parent(bottom, parent);
                tracing::info!(window = ?bottom, ?parent, given, "an alert given its act's first window as its parent");
            }
            for (at, ok) in added {
                if ok {
                    on.raise_group_settled(at);
                } else {
                    on.raise_group_skip(at);
                }
            }
            then(given);
        })));
        match parent {
            Some(parent) => parent.with(move |_| step.run(true)),
            // (The alerts are open on the display already: `AlertChain`
            // holds only those its sets finished opening.)
            None => step.run(false),
        }
    }
}

/// [`RaiseGroup::add_chain_over`]'s step, posted to the display thread:
/// with the parent's say if its looper runs it, else, dropped there
/// unrun (the window gone), without the parent.
struct ChainStep(Option<Box<dyn FnOnce(&mut crate::display::OnDisplay, bool) + Send>>);

impl ChainStep {
    fn run(mut self, parent_there: bool) {
        if let Some(step) = self.0.take() {
            display().post(move |on| step(on, parent_there));
        }
    }
}

impl Drop for ChainStep {
    fn drop(&mut self) {
        if let Some(step) = self.0.take() {
            display().post(move |on| step(on, false));
        }
    }
}

impl Default for RaiseGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RaiseGroup {
    fn drop(&mut self) {
        let (id, count) = (self.group.id, self.places);
        if count == 0 {
            return;
        }
        let mut kept = self.group.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.reached {
            drop(kept);
            display().post(move |on| on.raise_group_count(id, count));
        } else {
            kept.count = Some(count);
        }
    }
}

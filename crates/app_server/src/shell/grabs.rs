use std::cell::RefCell;

use smithay::{
    backend::input::InputTime,
    desktop::WindowSurface,
    input::{
        pointer::{
            AxisFrame, ButtonEvent, CursorImageStatus, Focus, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
        },
        touch::{GrabStartData as TouchGrabStartData, TouchGrab},
    },
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial, Size},
    wayland::{compositor::with_states, shell::xdg::SurfaceCachedState},
};

use super::{SurfaceData, WindowElement};
use crate::{
    focus::PointerFocusTarget,
    state::{AnvilState, Backend},
};

/// How far the pointer goes from a press on a window's tab before the
/// window moves, in points (the kit's lists' drag distance): a press and
/// release short of it is a click, which moves nothing, unzooms nothing
/// and takes no auto-tiled window out of its tile (Ben, 2026-11-04: a
/// click on a zoomed window's tab unzoomed it).
pub const MOVE_AFTER: f64 = 3.0;
/// The same for a finger (the touch screen's drag distance).
pub const TOUCH_MOVE_AFTER: f64 = 6.0;

pub struct PointerMoveSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: PointerGrabStartData<AnvilState<BackendData>>,
    pub window: WindowElement,
    pub initial_window_location: Point<i32, Logical>,
    /// The last pointer position, independent of where the window has drawn.
    pub last_location: Point<f64, Logical>,
    /// Another window of its app it is over, and where (`window_drop`):
    /// its app is told, and told where it is let go.
    pub over: Option<(WindowElement, Point<f64, Logical>)>,
    /// A click opens this bundle. A drag belongs to the entire frame.
    pub bundle_tab: Option<u64>,
    /// The pointer has gone `MOVE_AFTER` from the press: it's a move.
    pub started: bool,
    /// It was zoomed, and unzoomed as the move began (zoomed again if
    /// Escape ends the move).
    pub unzoomed: bool,
    /// Where it was as the move began (Escape puts it back).
    pub back_to: Option<Point<i32, Logical>>,
    /// Taken from inside with the drag key held (`begin_press_drag`), not
    /// by its tab or its own title bar: its top stays on the display
    /// (`below_display_top`), and out of a tile or a zoom it comes back
    /// with the pointer where it was on it (`snap::keeping_share`).
    pub inside: bool,
    /// Its window was put away while in hand (`abandon`): the move is
    /// over, and the press does nothing more till it's let go.
    pub abandoned: bool,
    /// How many times its window had been put away as the grab began
    /// (`WindowMeta::parkings`): `put_away` tells by it.
    pub parkings: u64,
    /// A finger works the pointer that moves it: it made the press that
    /// reached the seat, the first of that button's, and not a mouse
    /// beside a finger resting on the screen. Its band at the screen's
    /// edges is a finger's, as for a window that takes touch.
    pub finger: bool,
}

/// `delta` is past `distance` (a move, not a click).
fn past(delta: Point<f64, Logical>, distance: f64) -> bool {
    delta.x.hypot(delta.y) >= distance
}

/// `window`, in hand since it had been put away `since` times, was put
/// away (minimized or its workspace left: `park` takes it out of the
/// space and counts it), whether or not it's back by now. Its move or
/// resize is over at the next event, so the drag doesn't show it again or
/// go on resizing it. The press or touch stays in hand, doing nothing,
/// till it's let go: its release reaches no other window, the hidden app
/// hears nothing more, and a window restored meanwhile stays where it is.
/// (The grab does this itself: `park` can run inside the pointer's own
/// dispatch, where the pointer can't be asked.)
fn put_away<BackendData: Backend>(data: &AnvilState<BackendData>, window: &WindowElement, since: u64) -> bool {
    data.space.element_location(window).is_none() || parked(window, since)
}

/// `window` was put away (`park`) since it had been `since` times: what a
/// move or resize of it held went then (`put_down`), so a grab from
/// before touches none of it, nor whatever has taken the window since.
fn parked(window: &WindowElement, since: u64) -> bool {
    window.meta().parkings.get() != since
}

impl<BackendData: Backend + 'static> AnvilState<BackendData> {
    /// `window` is put away (`park`): a move or resize of it in hand is
    /// over now. Its grab holds the press or touch till it's let go and
    /// does nothing more (`put_away`, `parked`), so what the move or
    /// resize held goes here, by `window` alone and touching no pointer or
    /// touch (this can run inside the pointer's own dispatch): its guide,
    /// placing nothing; the auto-tiler's hold of it; the drop mark it
    /// showed over another window of its app; and a resize. The window
    /// keeps the size it was last asked for, where it is, anchored to no
    /// edge, so where it's put next holds; its app is told the resize
    /// ended; its own neighbours are let go of; and another resize of it
    /// may begin.
    pub(crate) fn put_down(&mut self, window: &WindowElement) {
        // Minimize, closing and a null buffer all end the wait for this window.
        self.felt.parked(window.id());
        self.snap_discard(window);
        self.auto_stop_moving(window);
        if window.meta().ghost.replace(false) {
            crate::window_drop::tell(window, None, false);
        }
        window.meta().resize_in_hand.set(false);
        window.meta().move_in_hand.set(false);
        let Some(surface) = window.wl_surface() else { return };
        // (A resize let go a moment ago waits to place the app's late
        // drawing by its edge: anchored to nothing now, too.)
        let resize = with_states(&surface, |states| match states.data_map.get::<RefCell<SurfaceData>>().map(|d| std::mem::take(&mut d.borrow_mut().resize_state)) {
            Some(ResizeState::Resizing(resize)) => Some(resize),
            _ => None,
        });
        let Some(resize) = resize else { return };
        let WindowSurface::Wayland(xdg) = window.0.underlying_surface();
        let asked = xdg.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Resizing);
            state.size
        });
        if asked.is_some_and(|size| size != resize.initial_window_size) {
            window.meta().counted_move();
        }
        // (With neighbours following, it goes with theirs, in the drag's
        // last round. Its app may have closed it: `toplevel_destroyed`.)
        if xdg.alive() && !self.drag_in_rounds_of(window) {
            xdg.send_pending_configure();
        }
        self.tile_drag_end_of(window);
    }

    /// The window the pointer or a finger is moving, unless it was put
    /// away since its move began (`put_away`). Only one window is moved
    /// at a time (`may_move`).
    pub(crate) fn moving_in_hand(&self) -> Option<WindowElement> {
        let by_pointer = self.pointer.with_grab(|_, g| g.downcast_ref::<PointerMoveSurfaceGrab<BackendData>>().filter(|m| !m.away(self)).map(|m| m.window.clone())).flatten();
        by_pointer.or_else(|| self.seat.get_touch()?.with_grab(|_, g| g.downcast_ref::<TouchMoveSurfaceGrab<BackendData>>().filter(|m| !m.away(self)).map(|m| m.window.clone())).flatten())
    }

    /// Whether a move of `window` may begin. Only one window is moved at
    /// a time on the whole desktop, since there is one guide and one set
    /// of its letters, and a window being resized isn't moved, nor a tile
    /// following another's resize till it has drawn the last size asked
    /// of it (`follows_a_drag`). A move asked for meanwhile, by either
    /// device, is refused, and the press or the finger does what it would
    /// have done with no move asked for.
    pub(crate) fn may_move(&self, window: &WindowElement) -> bool {
        self.moving_in_hand().is_none() && !window.meta().resize_in_hand.get() && !self.follows_a_drag(window)
    }

    /// Whether a resize of `window` may begin. Only one window is resized
    /// at a time on the whole desktop, since the tiled neighbours
    /// following a resize belong to one drag (`tile_drag`), and a window
    /// being moved isn't resized. A resize is refused as a move is
    /// (`may_move`).
    pub(crate) fn may_resize(&self, window: &WindowElement) -> bool {
        !self.space.elements().any(|w| w.meta().resize_in_hand.get()) && self.moving_in_hand().as_ref() != Some(window)
    }

    /// What the pointer's grab is: a move going on, one that is over, or
    /// neither.
    pub(crate) fn pointer_hold(&self) -> Hold {
        self.pointer
            .with_grab(|_, g| {
                if let Some(m) = g.downcast_ref::<PointerMoveSurfaceGrab<BackendData>>() {
                    if m.away(self) {
                        Hold::Over
                    } else if m.started || m.bundle_tab.is_some() {
                        Hold::Moving
                    } else {
                        Hold::Nothing
                    }
                } else if g.downcast_ref::<PointerResizeSurfaceGrab<BackendData>>().is_some_and(PointerResizeSurfaceGrab::over) || g.is::<HeldPress<BackendData>>() {
                    Hold::Over
                } else {
                    Hold::Nothing
                }
            })
            .unwrap_or(Hold::Nothing)
    }

    /// What the touch's grab is (as the pointer's, `pointer_hold`).
    pub(crate) fn touch_hold(&self) -> Hold {
        self.seat
            .get_touch()
            .and_then(|touch| {
                touch.with_grab(|_, g| {
                    if let Some(m) = g.downcast_ref::<TouchMoveSurfaceGrab<BackendData>>() {
                        if m.away(self) {
                            Hold::Over
                        } else if m.started {
                            Hold::Moving
                        } else {
                            Hold::Nothing
                        }
                    } else if g.downcast_ref::<TouchResizeSurfaceGrab<BackendData>>().is_some_and(TouchResizeSurfaceGrab::over) || g.is::<HeldTouch<BackendData>>() {
                        Hold::Over
                    } else {
                        Hold::Nothing
                    }
                })
            })
            .unwrap_or(Hold::Nothing)
    }

    /// Whether a finger moves or resizes a window, or is held after its
    /// move ended (`HeldTouch`): a new finger reaches no window then
    /// (`touch_down`), as none does a window that takes touch.
    pub(crate) fn touch_in_hand(&self) -> bool {
        self.seat
            .get_touch()
            .and_then(|touch| touch.with_grab(|_, g| g.is::<HeldTouch<BackendData>>() || g.is::<TouchMoveSurfaceGrab<BackendData>>() || g.is::<TouchResizeSurfaceGrab<BackendData>>()))
            .unwrap_or(false)
    }

    /// Whether letting go of `device`'s press would drop what the
    /// pointer holds: a window held down on in the Overview, a
    /// drag-and-drop, a window moved or resized, a tab dragged or slid
    /// along its strip, or a bundle's row or tab pressed or dragged, and
    /// a press on a window's tab or frame whose move, resize or tab drag
    /// is still to begin (`ssd_drag_pending`). (A finger working the
    /// pointer gives no other finger its press then, `touch_down`.)
    pub(crate) fn pointer_holds_a_drop(&self, device: &str) -> bool {
        if self.overview_held_by(device) || (self.dragging && !self.drag_by_touch) || self.bundles.tab_held() {
            return true;
        }
        if self.ssd_drag_pending.is_some_and(|serial| self.pointer.has_grab(serial)) {
            return true;
        }
        self.pointer
            .with_grab(|_, g| {
                g.is::<PointerMoveSurfaceGrab<BackendData>>()
                    || g.is::<PointerResizeSurfaceGrab<BackendData>>()
                    || g.is::<super::tabdrag::TabDragGrab<BackendData>>()
                    || g.is::<super::wm::TabSlideGrab<BackendData>>()
            })
            .unwrap_or(false)
    }

    /// Whether `serial` is the press's or the touch's whose move or
    /// resize is over (`Hold::Over`). A move or resize its app asks for
    /// with it begins nothing: that press or touch is spent till it's let
    /// go. The other device's serial is its own, and may begin one.
    pub(crate) fn spent_serial(&self, serial: Serial) -> bool {
        let pointer = self.pointer.has_grab(serial) && self.pointer_hold() == Hold::Over;
        pointer || (self.seat.get_touch().is_some_and(|touch| touch.has_grab(serial)) && self.touch_hold() == Hold::Over)
    }

    /// What the pointer holds ends now (a move or a drag-and-drop: its
    /// grab's `unset` does what that end does), and with a button still
    /// down, the press is held till every button is let go (`HeldPress`),
    /// so the release reaches no window. Escape does this (`escape_drag`),
    /// and so does a guide's letter (`snap_key`).
    pub(crate) fn hold_press(&mut self) {
        let pointer = self.pointer.clone();
        let (serial, time) = (SERIAL_COUNTER.next_serial(), InputTime::now());
        let start_data = pointer.grab_start_data();
        let Some(start_data) = start_data.filter(|_| !self.corner_buttons.is_empty()) else {
            pointer.unset_grab(self, serial, time);
            return;
        };
        // (Held by no window: Smithay drops a grab whose window has gone,
        // and its release would reach whatever is under the pointer.)
        let start_data = PointerGrabStartData { focus: None, ..start_data };
        pointer.set_grab(self, HeldPress { start_data }, serial, Focus::Clear);
        self.cursor_status = CursorImageStatus::default_named();
    }

    /// A finger's move ends now (its grab's `unset` does what that end
    /// does), and the finger is held till it lifts (`HeldTouch`): its
    /// motion reaches no window.
    pub(crate) fn hold_touch(&mut self) {
        let Some(touch) = self.seat.get_touch() else { return };
        let Some(start_data) = touch.grab_start_data() else { return };
        // (Held by no window, as a press is: `hold_press`. Its lift is
        // told to the window it touched by its slot.)
        let start_data = TouchGrabStartData { focus: None, ..start_data };
        touch.set_grab(self, HeldTouch { start_data }, SERIAL_COUNTER.next_serial());
    }
}

/// What a device's grab holds (`pointer_hold`, `touch_hold`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hold {
    /// Nothing moved or over: no grab, a press not yet moved, a resize
    /// going on, a menu's.
    Nothing,
    /// A window being moved (a bundle tab pressed counts from the press).
    Moving,
    /// A move or resize whose window was put away, a resize let go, or a
    /// press or finger held after its move ended (`HeldPress`,
    /// `HeldTouch`).
    Over,
}

/// A press whose move or drag-and-drop ended with a button still down
/// (`hold_press`): held, doing nothing, till every button is let go, so
/// its release reaches no window. The pointer still moves and shows the
/// arrow, and no window under it hears it or shows a hover. Further
/// presses go nowhere, and so does a second Escape (`escape_drag`). Once
/// every button is up, the window under the pointer has it at once
/// (`repoint_soon`), with no motion needed.
pub struct HeldPress<BackendData: Backend + 'static> {
    pub start_data: PointerGrabStartData<AnvilState<BackendData>>,
}

impl<BackendData: Backend> PointerGrab<AnvilState<BackendData>> for HeldPress<BackendData> {
    fn motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
    }

    fn relative_motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, None, event);
    }

    fn button(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &ButtonEvent) {
        // (No window has the pointer, so the button reaches none.)
        handle.button(data, event);
        // Over once no device holds a button down (`corner_buttons`, each
        // device's own, an overlay's press too: `held_press_free`). The
        // pointer goes to what is under it now (`unset`), not to where it
        // last moved, since the window it moved may have gone back from
        // under it.
        if data.corner_buttons.is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, false);
        }
    }

    fn axis(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _details: AxisFrame) {}

    fn frame(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>) {}

    fn gesture_swipe_begin(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GestureSwipeBeginEvent) {}

    fn gesture_swipe_update(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GestureSwipeUpdateEvent) {}

    fn gesture_swipe_end(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GestureSwipeEndEvent) {}

    fn gesture_pinch_begin(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GesturePinchBeginEvent) {}

    fn gesture_pinch_update(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GesturePinchUpdateEvent) {}

    fn gesture_pinch_end(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GesturePinchEndEvent) {}

    fn gesture_hold_begin(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GestureHoldBeginEvent) {}

    fn gesture_hold_end(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, _event: &GestureHoldEndEvent) {}

    fn start_data(&self) -> &PointerGrabStartData<AnvilState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut AnvilState<BackendData>) {
        // (Inside the pointer's own dispatch: once it's done.)
        data.repoint_soon();
    }
}

/// A finger whose move ended while it was still down (`hold_touch`):
/// held, doing nothing, till it lifts. Its motion reaches no window, and
/// a new finger reaches none till then. As at the end of any move, the
/// window that had its touch down is told it lifted (a touch down is
/// always ended for its app), and so is a window another finger was
/// already on when that one lifts.
pub struct HeldTouch<BackendData: Backend + 'static> {
    pub start_data: TouchGrabStartData<AnvilState<BackendData>>,
}

impl<BackendData: Backend> TouchGrab<AnvilState<BackendData>> for HeldTouch<BackendData> {
    fn down(
        &mut self,
        _data: &mut AnvilState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(<AnvilState<BackendData> as smithay::input::SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        _event: &smithay::input::touch::DownEvent,
    ) {
    }

    fn up(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, event: &smithay::input::touch::UpEvent) {
        // (A finger that reached no window, come down while held, ends
        // for none: Smithay sends an up only where it sent the down.)
        handle.up(data, event);
        if event.slot == self.start_data.slot {
            handle.unset_grab(self, data);
        }
    }

    fn motion(
        &mut self,
        _data: &mut AnvilState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(<AnvilState<BackendData> as smithay::input::SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        _event: &smithay::input::touch::MotionEvent,
    ) {
    }

    fn frame(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>) {
        handle.frame(data);
    }

    fn cancel(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>) {
        handle.cancel(data);
        handle.unset_grab(self, data);
    }

    fn shape(&mut self, _data: &mut AnvilState<BackendData>, _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, _event: &smithay::input::touch::ShapeEvent) {}

    fn orientation(
        &mut self,
        _data: &mut AnvilState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>,
        _event: &smithay::input::touch::OrientationEvent,
    ) {
    }

    fn start_data(&self) -> &smithay::input::touch::GrabStartData<AnvilState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut AnvilState<BackendData>) {}
}

/// The end of a move whose window was put away: its guide goes with
/// nothing placed, and the auto-tiler stops moving it, its tile still its
/// own.
fn moved_away<BackendData: Backend>(data: &mut AnvilState<BackendData>, window: &WindowElement) {
    data.move_cancelled = false;
    data.snap_discard(window);
    data.auto_stop_moving(window);
}

impl<BackendData: Backend> PointerMoveSurfaceGrab<BackendData> {
    /// Its window was put away while in hand, whether the grab has seen it
    /// yet or not (Escape reads it: `escape_drag`).
    pub(crate) fn away(&self, data: &AnvilState<BackendData>) -> bool {
        self.abandoned || put_away(data, &self.window, self.parkings)
    }

    /// Its window was put away: the move is over, once. Put away by `park`,
    /// what it held went then (`put_down`); taken out of the space some
    /// other way, it goes now (`moved_away`).
    fn abandon(&mut self, data: &mut AnvilState<BackendData>) {
        if std::mem::replace(&mut self.abandoned, true) || !self.started || parked(&self.window, self.parkings) {
            return;
        }
        self.window.meta().ghost.set(false);
        if self.over.take().is_some() {
            crate::window_drop::tell(&self.window, None, false);
        }
        moved_away(data, &self.window);
    }
}

impl<BackendData: Backend> PointerGrab<AnvilState<BackendData>> for PointerMoveSurfaceGrab<BackendData> {
    fn motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // While the grab is active, no client has pointer focus
        handle.motion(data, None, event);
        self.last_location = event.location;
        if put_away(data, &self.window, self.parkings) {
            self.abandon(data);
        }
        if self.abandoned {
            return;
        }

        let delta = event.location - self.start_data.location;
        if !self.started {
            if !past(delta, MOVE_AFTER) {
                return;
            }
            self.started = true;
            // Once a press turns into a drag, it is not a click: grabbing the
            // tab again soon after placing the window must not double-click
            // (roll up) it.
            self.window.decoration().last_press = None;
            // (Taken by its tab, it goes where the pointer takes it: no
            // longer where it was asked to be when it next draws, or when
            // its neighbours have drawn.)
            data.unfollow(&self.window);
            data.round_unmove(&self.window);
            self.window.meta().moved_on_purpose.set(true);
            self.back_to = data.space.element_location(&self.window);
            let from = data.space.element_geometry(&self.window).unwrap_or_default();
            // The drag guide comes up (`snap`; with the guide off, all the
            // same, the guide not shown): out of a tile or a zoom, it
            // glides to its own size again, its tab still under the
            // pointer (taken from inside, the pointer where it was on it).
            // One with no places (`snap_begin`), zoomed, unzooms as it's
            // taken away, under the pointer.
            match data.snap_begin(&self.window, from, self.start_data.location, event.location, self.inside, self.finger) {
                Some(at) => self.initial_window_location = at,
                None => {
                    if data.unzoom_to_move(&self.window) {
                        self.unzoomed = true;
                        self.initial_window_location = self.start_data.location.to_i32_round();
                    }
                }
            }
        }
        let moved = self.initial_window_location.to_f64() + delta;
        // (An auto-tiled window keeps its tile till let go. Moved from
        // inside, whether it moved is told before its top is kept on the
        // display: taken straight up from a tile at the top, it still
        // leaves the tile.)
        if moved.to_i32_round() != self.initial_window_location && !data.auto_moving(&self.window) {
            data.forget_tile(&self.window);
        }
        // Taken from inside, its top stays in reach. Each motion clamps
        // where the pointer's travel takes it: the tab stops at the top
        // while the pointer goes on, and the window comes away again once
        // the pointer is back where it took hold.
        let new_location = if self.inside { data.below_display_top(moved, event.location) } else { moved };
        // Move the guide to another display if the pointer crossed onto
        // one; pointer position never places or resizes the window (at an
        // edge of the screen, with “Snap at screen edges” on, it shows
        // where letting go puts it).
        data.snap_motion(&self.window, event.location);

        // (Still on its way back under the pointer, out of a place: there
        // it's headed, at the size it's getting back to.)
        if data.gliding(&self.window) {
            data.glide_under(&self.window, new_location.to_i32_round());
        } else {
            data.follower_moved(&self.window, new_location.to_i32_round());
            // The press already chose the active window. An alert over
            // the one being moved can still have the keyboard.
            data.space.map_element(self.window.clone(), new_location.to_i32_round(), false);
        }
        if self.bundle_tab.is_some() {
            return;
        }
        // Over another of its app's windows (a window let go on another's
        // tab strip becomes tabs there): its app is told. Not while an
        // edge's outline shows, since letting go puts it there.
        let over = if data.snap_at_edge(&self.window) { None } else { data.own_window_under(&self.window, event.location) };
        if over.is_some() || self.over.is_some() {
            crate::window_drop::tell(&self.window, over.as_ref().map(|(w, at)| (w, *at)), false);
        }
        self.window.meta().ghost.set(over.is_some());
        self.over = over;
    }

    fn relative_motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &ButtonEvent) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            // (Not a click once its window was put away: `away`.)
            if let Some(id) = self.bundle_tab
                && !self.started
                && event.button == self.start_data.button
                && !self.away(data)
            {
                let w = self.window.clone();
                let at = self.last_location;
                data.handle.insert_idle(move |state| {
                    if !state.lock.locked()
                        && state.bundles.of(w.id()).is_some_and(|b| b.id() == id)
                        && let Some(origin) = state.space.element_location(&w)
                        && w.decoration().hit(&w.window_label(), w.content_size(), at - origin.to_f64()) == super::deco::Part::Bundle
                    {
                        let _ = state.open_bundle(&w);
                    }
                });
            }
            // No more buttons are pressed, release the grab.
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, details: AxisFrame) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureSwipeBeginEvent) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureSwipeUpdateEvent) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureSwipeEndEvent) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GesturePinchBeginEvent) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GesturePinchUpdateEvent) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GesturePinchEndEvent) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureHoldBeginEvent) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureHoldEndEvent) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<AnvilState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut AnvilState<BackendData>) {
        // However it ends, the move is over and its mark goes
        // (`WindowMeta::move_in_hand`). Put away since it began, the
        // window lost the mark then (`put_down`), and another move may
        // hold it now.
        if !parked(&self.window, self.parkings) {
            self.window.meta().move_in_hand.set(false);
        }
        // A click: nothing moved.
        if !self.started {
            data.move_cancelled = false;
            return;
        }
        // (Put away: over already, or now. An Escape meanwhile is for
        // nothing.)
        if self.away(data) {
            self.abandon(data);
            data.move_cancelled = false;
            return;
        }
        // Escape: back where it was, as it was (zoomed again; an
        // auto-tiled one in its tile), nothing told it was let go anywhere.
        if std::mem::take(&mut data.move_cancelled) {
            self.window.meta().ghost.set(false);
            if self.over.take().is_some() {
                crate::window_drop::tell(&self.window, None, false);
            }
            // (One that snaps glides back, as it was: `snap`.)
            if data.snap_end(&self.window, super::snap::End::Cancelled) {
                return;
            }
            if let Some(at) = self.back_to {
                data.space.map_element(self.window.clone(), at, false);
            }
            if self.unzoomed {
                data.zoom_window(&self.window);
            }
            data.auto_dropped(&self.window, self.start_data.location);
            return;
        }
        // Let go where it was taken: a move by hand, counted
        // (`WindowMeta::counted_move`).
        self.window.meta().counted_move();
        // Placed by a drag-guide key, or let go at an edge's outline:
        // it's there (`snap`).
        // (Over another window's tab, while it shows so: an edge's zone
        // shown with the pointer still takes that away, `snap_relay`.)
        let hovering = self.window.meta().ghost.replace(false);
        if data.snap_end(&self.window, super::snap::End::Dropped) {
            if self.over.take().is_some() && hovering {
                crate::window_drop::tell(&self.window, None, false);
            }
            return;
        }
        if let Some((onto, at)) = self.over.take().filter(|_| hovering) {
            crate::window_drop::tell(&self.window, Some((&onto, at)), true);
        }
        data.auto_dropped(&self.window, self.last_location);
    }
}

pub struct TouchMoveSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: TouchGrabStartData<AnvilState<BackendData>>,
    pub window: WindowElement,
    pub initial_window_location: Point<i32, Logical>,
    /// The last position of the finger that started the move.
    pub last_location: Point<f64, Logical>,
    /// The finger has gone `TOUCH_MOVE_AFTER` from where it touched.
    pub started: bool,
    /// The touch was taken away (a gesture began, the screen went), or
    /// Escape was pressed (`escape_drag`): the window is as it was, not
    /// let go where it is.
    pub cancelled: bool,
    /// It was zoomed, and unzoomed as the move began (zoomed again if the
    /// move is cancelled).
    pub unzoomed: bool,
    /// Where it was as the move began (a cancel puts it back).
    pub back_to: Option<Point<i32, Logical>>,
    /// Its window was put away while in hand (`abandon`): the move is
    /// over, and the finger does nothing more till it's lifted.
    pub abandoned: bool,
    /// How many times its window had been put away as the grab began
    /// (`WindowMeta::parkings`): `put_away` tells by it.
    pub parkings: u64,
}

impl<BackendData: Backend> TouchMoveSurfaceGrab<BackendData> {
    /// Its window was put away while in hand, whether the grab has seen it
    /// yet or not (a guide's letter reads it: `snap_key`).
    pub(crate) fn away(&self, data: &AnvilState<BackendData>) -> bool {
        self.abandoned || put_away(data, &self.window, self.parkings)
    }

    /// Its window was put away: the move is over, once (as a pointer's,
    /// `PointerMoveSurfaceGrab::abandon`).
    fn abandon(&mut self, data: &mut AnvilState<BackendData>) {
        if std::mem::replace(&mut self.abandoned, true) || !self.started || parked(&self.window, self.parkings) {
            return;
        }
        moved_away(data, &self.window);
    }
}

impl<BackendData: Backend> TouchGrab<AnvilState<BackendData>> for TouchMoveSurfaceGrab<BackendData> {
    fn down(
        &mut self,
        _data: &mut AnvilState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(<AnvilState<BackendData> as smithay::input::SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        _event: &smithay::input::touch::DownEvent,
    ) {
    }

    fn up(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, event: &smithay::input::touch::UpEvent) {
        // A finger already on another window lifts for its app as usual.
        handle.up(data, event);
        if event.slot == self.start_data.slot {
            handle.unset_grab(self, data);
        }
    }

    fn motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(<AnvilState<BackendData> as smithay::input::SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        event: &smithay::input::touch::MotionEvent,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }
        if put_away(data, &self.window, self.parkings) {
            self.abandon(data);
        }
        if self.abandoned {
            return;
        }

        self.last_location = event.location;
        let delta = event.location - self.start_data.location;
        if !self.started {
            if !past(delta, TOUCH_MOVE_AFTER) {
                return;
            }
            self.started = true;
            // Once a press turns into a drag, it is not a click: grabbing the
            // tab again soon after placing the window must not double-click
            // (roll up) it.
            self.window.decoration().last_press = None;
            data.unfollow(&self.window);
            data.round_unmove(&self.window);
            self.back_to = data.space.element_location(&self.window);
            // (Its places come up, as when it's moved by the pointer:
            // `snap`.)
            let from = data.space.element_geometry(&self.window).unwrap_or_default();
            match data.snap_begin(&self.window, from, self.start_data.location, event.location, false, true) {
                Some(at) => self.initial_window_location = at,
                None => {
                    if data.unzoom_to_move(&self.window) {
                        self.unzoomed = true;
                        self.initial_window_location = self.start_data.location.to_i32_round();
                    }
                }
            }
        }
        let new_location = self.initial_window_location.to_f64() + delta;
        // (An auto-tiled window keeps its tile till let go.)
        if new_location.to_i32_round() != self.initial_window_location && !data.auto_moving(&self.window) {
            data.forget_tile(&self.window);
        }
        data.snap_motion(&self.window, event.location);
        if data.gliding(&self.window) {
            data.glide_under(&self.window, new_location.to_i32_round());
        } else {
            data.follower_moved(&self.window, new_location.to_i32_round());
            data.space.map_element(self.window.clone(), new_location.to_i32_round(), false);
        }
    }

    fn frame(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>) {
        handle.frame(data);
    }

    fn cancel(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>) {
        self.cancelled = true;
        handle.cancel(data);
        handle.unset_grab(self, data);
    }

    fn shape(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, event: &smithay::input::touch::ShapeEvent) {
        handle.shape(data, event);
    }

    fn orientation(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, event: &smithay::input::touch::OrientationEvent) {
        handle.orientation(data, event);
    }

    fn start_data(&self) -> &smithay::input::touch::GrabStartData<AnvilState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut AnvilState<BackendData>) {
        // (Its mark goes as a pointer's move's does.)
        if !parked(&self.window, self.parkings) {
            self.window.meta().move_in_hand.set(false);
        }
        // (Escape, as the pointer's is: `escape_drag`.)
        let cancelled = std::mem::take(&mut data.move_cancelled) || self.cancelled;
        // A tap: nothing moved.
        if !self.started {
            return;
        }
        if self.abandoned || put_away(data, &self.window, self.parkings) {
            self.abandon(data);
            return;
        }
        // Placed by a key, or let go at an edge's outline: it's there;
        // taken away: as it was (`snap`).
        let how = if cancelled { super::snap::End::Cancelled } else { super::snap::End::Dropped };
        if !cancelled {
            self.window.meta().counted_move();
        }
        if data.snap_end(&self.window, how) {
            return;
        }
        // Taken away with no places: back where it was, as it was (as
        // the pointer's move, `PointerMoveSurfaceGrab::unset`).
        if cancelled {
            if let Some(at) = self.back_to {
                data.space.map_element(self.window.clone(), at, false);
            }
            if self.unzoomed {
                data.zoom_window(&self.window);
            }
            data.auto_dropped(&self.window, self.start_data.location);
            return;
        }
        data.auto_dropped(&self.window, self.last_location);
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct ResizeEdge: u32 {
        const NONE = 0;
        const TOP = 1;
        const BOTTOM = 2;
        const LEFT = 4;
        const TOP_LEFT = 5;
        const BOTTOM_LEFT = 6;
        const RIGHT = 8;
        const TOP_RIGHT = 9;
        const BOTTOM_RIGHT = 10;
    }
}

impl From<xdg_toplevel::ResizeEdge> for ResizeEdge {
    #[inline]
    fn from(x: xdg_toplevel::ResizeEdge) -> Self {
        Self::from_bits(x as u32).unwrap()
    }
}

impl From<ResizeEdge> for xdg_toplevel::ResizeEdge {
    #[inline]
    fn from(x: ResizeEdge) -> Self {
        Self::try_from(x.bits()).unwrap()
    }
}

/// Ask for the size being dragged to, unless the client hasn't yet answered
/// the last one: a configure per pointer motion would queue up faster than
/// the client can draw, and the window would lag ever further behind. What
/// waits goes out on the client's next commit (`resize_caught_up`).
pub(super) fn send_when_caught_up(xdg: &smithay::wayland::shell::xdg::ToplevelSurface) {
    if !awaiting_ack(xdg) {
        xdg.send_pending_configure();
    }
}

pub(super) fn awaiting_ack(xdg: &smithay::wayland::shell::xdg::ToplevelSurface) -> bool {
    with_states(xdg.wl_surface(), |states| states.data_map.get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>().is_some_and(|d| !d.lock().unwrap().pending_configures().is_empty()))
}

#[derive(Default)]
struct RepeatedPlace(std::cell::Cell<Option<Serial>>);

/// A floating window can change its size after drawing at the size we
/// asked for. Smithay compares two requests, so an explicit Place at
/// that size needs another configure if the window no longer fits it.
pub(crate) fn repeat_place_if_needed(window: &WindowElement) {
    let WindowSurface::Wayland(t) = window.0.underlying_surface();
    if t.is_initial_configure_sent() && !awaiting_ack(t) && !settling(t) && super::groups::size_undrawn(window) {
        let serial = t.send_configure();
        with_states(t.wl_surface(), |states| states.data_map.get_or_insert(RepeatedPlace::default).0.set(Some(serial)));
    }
}

/// The size it was last asked and hasn't drawn yet, if any: one waiting
/// to go, sent and not answered, or answered and not yet committed
/// (`Some(None)`: asked to choose its own). Only the size: a configure
/// that changes just a state, activated say, needn't be drawn again, and
/// a kit app doesn't.
fn undrawn_ask(xdg: &smithay::wayland::shell::xdg::ToplevelSurface) -> Option<Option<Size<i32, Logical>>> {
    use smithay::wayland::shell::xdg::{ToplevelCachedState, XdgToplevelSurfaceData};
    with_states(xdg.wl_surface(), |states| {
        let data = states.data_map.get::<XdgToplevelSurfaceData>()?.lock().unwrap();
        // The size of the configure its last commit drew (none: not yet
        // mapped, nothing on screen to settle).
        let (drawn, committed) = states.cached_state.get::<ToplevelCachedState>().current().last_acked.as_ref().map(|c| (c.state.size, c.serial))?;
        // A repeated Place asks for the same size. Only its serial can
        // tell us when the client has committed its answer.
        let repeated = states.data_map.get::<RepeatedPlace>().is_some_and(|place| {
            let Some(serial) = place.0.get() else { return false };
            if committed.is_no_older_than(&serial) {
                place.0.set(None);
                return false;
            }
            true
        });
        let asked = data
            .server_pending
            .as_ref()
            .filter(|_| data.has_pending_changes())
            .map(|s| s.size)
            .or_else(|| data.pending_configures().last().map(|c| c.state.size))
            .or_else(|| data.last_acked.as_ref().map(|c| c.state.size))?;
        (data.initial_configure_sent && (asked != drawn || repeated)).then_some(asked)
    })
}

/// Whether a size other than the one it last drew is still on its way to
/// it: sent and not answered, or answered and not yet drawn. (The size it
/// was last asked, `undrawn_ask`, can be the one it shows, with another
/// asked before that still to be drawn.)
pub(super) fn size_in_flight(xdg: &smithay::wayland::shell::xdg::ToplevelSurface) -> bool {
    use smithay::wayland::shell::xdg::{ToplevelCachedState, XdgToplevelSurfaceData};
    with_states(xdg.wl_surface(), |states| {
        let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else { return false };
        let data = data.lock().unwrap();
        let Some(drawn) = states.cached_state.get::<ToplevelCachedState>().current().last_acked.as_ref().map(|c| c.state.size) else { return false };
        data.pending_configures().iter().chain(data.last_acked.as_ref()).any(|c| c.state.size != drawn)
    })
}

/// It hasn't yet drawn the size it was last asked (`WindowInfo::settling`).
pub fn settling(xdg: &smithay::wayland::shell::xdg::ToplevelSurface) -> bool {
    undrawn_ask(xdg).is_some()
}

/// The content size it was asked and is on its way to, while it hasn't
/// drawn it yet.
pub fn heading_size(xdg: &smithay::wayland::shell::xdg::ToplevelSurface) -> Option<Size<i32, Logical>> {
    undrawn_ask(xdg).flatten().filter(|s| s.w > 0 && s.h > 0)
}

/// The client committed: send the size the drag got to meanwhile.
pub fn resize_caught_up(xdg: &smithay::wayland::shell::xdg::ToplevelSurface) {
    if xdg.has_pending_changes() {
        send_when_caught_up(xdg);
    }
}

/// A resize let go (`serial`): the window asked for its last size
/// (`last`), no longer resizing, and its left and top sides where the drag
/// left them, if it was by those. `initial`: where it began, and its size.
fn end_resize<BackendData: Backend>(
    data: &mut AnvilState<BackendData>,
    window: &WindowElement,
    edges: ResizeEdge,
    initial: (Point<i32, Logical>, Size<i32, Logical>),
    last: Size<i32, Logical>,
    serial: Serial,
) {
    // (A resize ended, let go or taken away: it keeps the size it got to.)
    if last != initial.1 {
        window.meta().counted_move();
    }
    let WindowSurface::Wayland(xdg) = window.0.underlying_surface();
    xdg.with_pending_state(|state| {
        state.states.unset(xdg_toplevel::State::Resizing);
        state.size = Some(last);
    });
    // (With neighbours following, it goes with theirs, in the drag's last
    // round: `tile_drag_end`.)
    if !data.drag_in_rounds_of(window) {
        xdg.send_pending_configure();
    }
    let mut anchored_at = data.space.element_location(window);
    if edges.intersects(ResizeEdge::TOP_LEFT)
        && let Some(location) = anchored_at.as_mut()
    {
        let geometry = window.0.geometry();
        if edges.intersects(ResizeEdge::LEFT) {
            location.x = initial.0.x + (initial.1.w - geometry.size.w);
        }
        if edges.intersects(ResizeEdge::TOP) {
            location.y = initial.0.y + (initial.1.h - geometry.size.h);
        }
        data.space.map_element(window.clone(), *location, false);
    }
    with_states(&window.wl_surface().unwrap(), |states| {
        let mut data = states.data_map.get::<RefCell<SurfaceData>>().unwrap().borrow_mut();
        if let ResizeState::Resizing(resize) = data.resize_state {
            data.resize_state = match anchored_at {
                Some(location) => ResizeState::WaitingForFinalAck(ReleasedResize { resize, location }, serial),
                None => ResizeState::NotResizing,
            };
        } else {
            panic!("invalid resize state: {:?}", data.resize_state);
        }
    });
}

/// Information about the resize operation.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ResizeData {
    /// The edges the surface is being resized with.
    pub edges: ResizeEdge,
    /// The initial window location.
    pub initial_window_location: Point<i32, Logical>,
    /// The initial window size (geometry width and height).
    pub initial_window_size: Size<i32, Logical>,
}

/// A released resize can place a late buffer while the window stays
/// where the resize last put it.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ReleasedResize {
    pub resize: ResizeData,
    pub location: Point<i32, Logical>,
}

/// State of the resize operation.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
pub enum ResizeState {
    /// The surface is not being resized.
    #[default]
    NotResizing,
    /// The surface is currently being resized.
    Resizing(ResizeData),
    /// The resize has finished, and the surface needs to ack the final configure.
    WaitingForFinalAck(ReleasedResize, Serial),
    /// The resize has finished, and the surface needs to commit its final state.
    WaitingForCommit(ReleasedResize),
}

pub struct PointerResizeSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: PointerGrabStartData<AnvilState<BackendData>>,
    pub window: WindowElement,
    pub edges: ResizeEdge,
    /// The drag key and right button took an edge from inside the window.
    pub inside: bool,
    pub initial_window_location: Point<i32, Logical>,
    pub initial_window_size: Size<i32, Logical>,
    pub last_window_size: Size<i32, Logical>,
    /// The resize is over (`finish`): let go, or its window put away, the
    /// press doing nothing more till it's let go.
    pub finished: bool,
    /// How many times its window had been put away as the grab began
    /// (`WindowMeta::parkings`): `put_away` tells by it.
    pub parkings: u64,
}

impl<BackendData: Backend> PointerResizeSurfaceGrab<BackendData> {
    /// The resize is over (let go or its window put away), whether the
    /// grab has seen it yet or not: the press is held till it's let go,
    /// and Escape goes nowhere (`escape_drag`).
    pub(crate) fn over(&self) -> bool {
        self.finished || parked(&self.window, self.parkings)
    }

    /// The resize is over, once: its window asked for the size it got to,
    /// and its neighbours let go of (`end_resize`, `tile_drag_end`). Put
    /// away (`park`), all that was done then (`put_down`), and the window
    /// may be another resize's since.
    fn finish(&mut self, data: &mut AnvilState<BackendData>, serial: Serial) {
        if std::mem::replace(&mut self.finished, true) || parked(&self.window, self.parkings) {
            return;
        }
        // If toplevel is dead, we can't resize it.
        if self.window.alive() {
            end_resize(data, &self.window, self.edges, (self.initial_window_location, self.initial_window_size), self.last_window_size, serial);
        }
        // After its last size went: the neighbours keep their parts,
        // and an auto-tiled split moves just there, asking the window for
        // the size that gives it.
        data.tile_drag_end_of(&self.window);
    }
}

impl<BackendData: Backend> PointerGrab<AnvilState<BackendData>> for PointerResizeSurfaceGrab<BackendData> {
    fn motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // While the grab is active, no client has pointer focus
        handle.motion(data, None, event);

        if put_away(data, &self.window, self.parkings) {
            self.finish(data, event.serial);
        }
        // Closed by its app, it is put down as one put away is
        // (`toplevel_destroyed`), and the press held till it's let go.
        if self.finished || !self.window.alive() {
            return;
        }
        let e = self.edges;
        data.tile_drag_begin(&self.window, &super::tiling::sides_of(e.intersects(ResizeEdge::LEFT), e.intersects(ResizeEdge::RIGHT), e.intersects(ResizeEdge::TOP), e.intersects(ResizeEdge::BOTTOM)));

        let (mut dx, mut dy) = (event.location - self.start_data.location).into();

        let mut new_window_width = self.initial_window_size.w;
        let mut new_window_height = self.initial_window_size.h;

        let left_right = ResizeEdge::LEFT | ResizeEdge::RIGHT;
        let top_bottom = ResizeEdge::TOP | ResizeEdge::BOTTOM;

        if self.edges.intersects(left_right) {
            if self.edges.intersects(ResizeEdge::LEFT) {
                dx = -dx;
            }

            new_window_width = (self.initial_window_size.w as f64 + dx) as i32;
        }

        if self.edges.intersects(top_bottom) {
            if self.edges.intersects(ResizeEdge::TOP) {
                // The pointer can travel farther than the tab. Limit the
                // requested height so the opposite edge stays anchored.
                dy = if self.inside {
                    let start = self.initial_window_location.to_f64();
                    let moved = start + (event.location - self.start_data.location);
                    start.y - data.below_display_top(moved, event.location).y
                } else {
                    -dy
                };
            }

            new_window_height = (self.initial_window_size.h as f64 + dy) as i32;
        }

        let (min_size, max_size) = if let Some(surface) = self.window.wl_surface() {
            with_states(&surface, |states| {
                let mut guard = states.cached_state.get::<SurfaceCachedState>();
                let data = guard.current();
                (data.min_size, data.max_size)
            })
        } else {
            ((0, 0).into(), (0, 0).into())
        };

        let min_width = min_size.w.max(1);
        let min_height = min_size.h.max(1);
        let max_width = if max_size.w == 0 { i32::MAX } else { max_size.w };
        let max_height = if max_size.h == 0 { i32::MAX } else { max_size.h };

        // Tiled neighbours keep a minimum size, and follow.
        let init = self.initial_window_size;
        let (dw, dh) = data.tile_drag_limit((new_window_width - init.w, new_window_height - init.h));
        (new_window_width, new_window_height) = (init.w + dw, init.h + dh);
        new_window_width = new_window_width.max(min_width).min(max_width);
        new_window_height = new_window_height.max(min_height).min(max_height);
        // (With neighbours following, its size goes with theirs, in a
        // round: `rounds`.)
        let rounds = data.tile_drag_want((new_window_width - init.w, new_window_height - init.h));

        self.last_window_size = (new_window_width, new_window_height).into();

        match &self.window.0.underlying_surface() {
            WindowSurface::Wayland(xdg) => {
                xdg.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Resizing);
                    state.size = Some(self.last_window_size);
                });
                if rounds {
                    data.tile_drag_next();
                } else {
                    send_when_caught_up(xdg);
                }
            }
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &ButtonEvent) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            self.finish(data, event.serial);
            // No more buttons are pressed, release the grab.
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, details: AxisFrame) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureSwipeBeginEvent) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureSwipeUpdateEvent) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureSwipeEndEvent) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GesturePinchBeginEvent) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GesturePinchUpdateEvent) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GesturePinchEndEvent) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureHoldBeginEvent) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(&mut self, data: &mut AnvilState<BackendData>, handle: &mut PointerInnerHandle<'_, AnvilState<BackendData>>, event: &GestureHoldEndEvent) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<AnvilState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut AnvilState<BackendData>) {
        // However it ends (let go, taken away, another grab in its place),
        // the resize is over, and its window free to be resized again: the
        // two stay in step (`WindowMeta::resize_in_hand`). Put away since
        // it began, the window was freed then (`put_down`), and another
        // resize may hold it now.
        self.finish(data, smithay::utils::SERIAL_COUNTER.next_serial());
        if !parked(&self.window, self.parkings) {
            self.window.meta().resize_in_hand.set(false);
        }
    }
}

pub struct TouchResizeSurfaceGrab<BackendData: Backend + 'static> {
    pub start_data: TouchGrabStartData<AnvilState<BackendData>>,
    pub window: WindowElement,
    pub edges: ResizeEdge,
    pub initial_window_location: Point<i32, Logical>,
    pub initial_window_size: Size<i32, Logical>,
    pub last_window_size: Size<i32, Logical>,
    /// The resize is over (`finish`): lifted, or its window put away, the
    /// finger doing nothing more till it's lifted.
    pub finished: bool,
    /// How many times its window had been put away as the grab began
    /// (`WindowMeta::parkings`): `put_away` tells by it.
    pub parkings: u64,
}

impl<BackendData: Backend> TouchResizeSurfaceGrab<BackendData> {
    /// The resize is over (as a pointer's, `PointerResizeSurfaceGrab::over`).
    pub(crate) fn over(&self) -> bool {
        self.finished || parked(&self.window, self.parkings)
    }

    /// The resize is over, once (as a pointer's,
    /// `PointerResizeSurfaceGrab::finish`).
    fn finish(&mut self, data: &mut AnvilState<BackendData>, serial: Serial) {
        if std::mem::replace(&mut self.finished, true) || parked(&self.window, self.parkings) {
            return;
        }
        if self.window.alive() {
            end_resize(data, &self.window, self.edges, (self.initial_window_location, self.initial_window_size), self.last_window_size, serial);
        }
        data.tile_drag_end_of(&self.window);
    }
}

impl<BackendData: Backend> TouchGrab<AnvilState<BackendData>> for TouchResizeSurfaceGrab<BackendData> {
    fn down(
        &mut self,
        _data: &mut AnvilState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(<AnvilState<BackendData> as smithay::input::SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        _event: &smithay::input::touch::DownEvent,
    ) {
    }

    fn up(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, event: &smithay::input::touch::UpEvent) {
        // Its app is told the finger lifted, as a move's is, and a finger
        // already on another window lifts for that window's.
        handle.up(data, event);
        if event.slot == self.start_data.slot {
            self.finish(data, event.serial);
            handle.unset_grab(self, data);
        }
    }

    fn motion(
        &mut self,
        data: &mut AnvilState<BackendData>,
        _handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>,
        _focus: Option<(<AnvilState<BackendData> as smithay::input::SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        event: &smithay::input::touch::MotionEvent,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }

        if put_away(data, &self.window, self.parkings) {
            self.finish(data, smithay::utils::SERIAL_COUNTER.next_serial());
        }
        // Closed by its app: the finger held till it lifts (as a press
        // is, `PointerResizeSurfaceGrab::motion`).
        if self.finished || !self.window.alive() {
            return;
        }
        let e = self.edges;
        data.tile_drag_begin(&self.window, &super::tiling::sides_of(e.intersects(ResizeEdge::LEFT), e.intersects(ResizeEdge::RIGHT), e.intersects(ResizeEdge::TOP), e.intersects(ResizeEdge::BOTTOM)));

        let (mut dx, mut dy) = (event.location - self.start_data.location).into();

        let mut new_window_width = self.initial_window_size.w;
        let mut new_window_height = self.initial_window_size.h;

        let left_right = ResizeEdge::LEFT | ResizeEdge::RIGHT;
        let top_bottom = ResizeEdge::TOP | ResizeEdge::BOTTOM;

        if self.edges.intersects(left_right) {
            if self.edges.intersects(ResizeEdge::LEFT) {
                dx = -dx;
            }

            new_window_width = (self.initial_window_size.w as f64 + dx) as i32;
        }

        if self.edges.intersects(top_bottom) {
            if self.edges.intersects(ResizeEdge::TOP) {
                dy = -dy;
            }

            new_window_height = (self.initial_window_size.h as f64 + dy) as i32;
        }

        let (min_size, max_size) = if let Some(surface) = self.window.wl_surface() {
            with_states(&surface, |states| {
                let mut guard = states.cached_state.get::<SurfaceCachedState>();
                let data = guard.current();
                (data.min_size, data.max_size)
            })
        } else {
            ((0, 0).into(), (0, 0).into())
        };

        let min_width = min_size.w.max(1);
        let min_height = min_size.h.max(1);
        let max_width = if max_size.w == 0 { i32::MAX } else { max_size.w };
        let max_height = if max_size.h == 0 { i32::MAX } else { max_size.h };

        // Tiled neighbours keep a minimum size, and follow.
        let init = self.initial_window_size;
        let (dw, dh) = data.tile_drag_limit((new_window_width - init.w, new_window_height - init.h));
        (new_window_width, new_window_height) = (init.w + dw, init.h + dh);
        new_window_width = new_window_width.max(min_width).min(max_width);
        new_window_height = new_window_height.max(min_height).min(max_height);
        // (With neighbours following, its size goes with theirs, in a
        // round: `rounds`.)
        let rounds = data.tile_drag_want((new_window_width - init.w, new_window_height - init.h));

        self.last_window_size = (new_window_width, new_window_height).into();

        match self.window.0.underlying_surface() {
            WindowSurface::Wayland(xdg) => {
                xdg.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Resizing);
                    state.size = Some(self.last_window_size);
                });
                if rounds {
                    data.tile_drag_next();
                } else {
                    send_when_caught_up(xdg);
                }
            }
        }
    }

    fn frame(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>) {
        handle.frame(data);
    }

    fn cancel(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>) {
        handle.cancel(data);
        handle.unset_grab(self, data);
    }

    fn shape(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, event: &smithay::input::touch::ShapeEvent) {
        handle.shape(data, event);
    }

    fn orientation(&mut self, data: &mut AnvilState<BackendData>, handle: &mut smithay::input::touch::TouchInnerHandle<'_, AnvilState<BackendData>>, event: &smithay::input::touch::OrientationEvent) {
        handle.orientation(data, event);
    }

    fn start_data(&self) -> &smithay::input::touch::GrabStartData<AnvilState<BackendData>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut AnvilState<BackendData>) {
        // However it ends (let go, taken away, another grab in its place),
        // the resize is over, and its window free to be resized again: the
        // two stay in step (`WindowMeta::resize_in_hand`). Put away since
        // it began, the window was freed then (`put_down`), and another
        // resize may hold it now.
        self.finish(data, smithay::utils::SERIAL_COUNTER.next_serial());
        if !parked(&self.window, self.parkings) {
            self.window.meta().resize_in_hand.set(false);
        }
    }
}

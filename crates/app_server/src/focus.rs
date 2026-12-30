use std::{borrow::Cow, sync::Arc};

pub(crate) mod entry;

pub use smithay::{
    backend::input::{InputTime, KeyState},
    desktop::{LayerSurface, PopupKind},
    input::{
        Seat,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{AxisFrame, ButtonEvent, MotionEvent, PointerTarget, RelativeMotionEvent},
    },
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Serial},
    wayland::seat::WaylandFocus,
};
use smithay::{
    desktop::{Window, WindowSurface},
    input::{
        dnd::{DndFocus, OfferData, Source},
        pointer::{
            GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
        },
        tablet::tool::TabletToolTarget,
        touch::{FrameMarker, TouchTarget},
    },
    reexports::wayland_server::DisplayHandle,
    utils::{Logical, Point},
    wayland::selection::data_device::WlOfferData,
};

use crate::{
    shell::{SSD, WindowElement},
    state::{AnvilState, Backend},
};

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum KeyboardFocusTarget {
    Window(Window),
    /// The frame owns the keyboard. Its client has no keyboard or clipboard focus.
    Bundle(WindowElement),
    LayerSurface(LayerSurface),
    Popup(PopupKind),
    /// A bare surface: the lock screen's.
    Surface(WlSurface),
}

impl IsAlive for KeyboardFocusTarget {
    #[inline]
    fn alive(&self) -> bool {
        match self {
            KeyboardFocusTarget::Window(w) => w.alive(),
            KeyboardFocusTarget::Bundle(w) => w.alive(),
            KeyboardFocusTarget::LayerSurface(l) => l.alive(),
            KeyboardFocusTarget::Popup(p) => p.alive(),
            KeyboardFocusTarget::Surface(s) => s.is_alive(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum PointerFocusTarget {
    WlSurface(WlSurface),
    SSD(SSD),
}

impl IsAlive for PointerFocusTarget {
    #[inline]
    fn alive(&self) -> bool {
        match self {
            PointerFocusTarget::WlSurface(w) => w.alive(),
            PointerFocusTarget::SSD(x) => x.alive(),
        }
    }
}

impl From<PointerFocusTarget> for WlSurface {
    #[inline]
    fn from(target: PointerFocusTarget) -> Self {
        target.wl_surface().unwrap().into_owned()
    }
}

impl KeyboardFocusTarget {
    fn inner_keyboard_target<BackendData: Backend>(&self) -> Option<&dyn KeyboardTarget<AnvilState<BackendData>>> {
        Some(match self {
            Self::Bundle(_) => return None,
            Self::Window(w) => match w.underlying_surface() {
                WindowSurface::Wayland(w) => w.wl_surface(),
            },
            Self::LayerSurface(l) => l.wl_surface(),
            Self::Popup(p) => p.wl_surface(),
            Self::Surface(s) => s,
        })
    }
}

impl PointerFocusTarget {
    fn inner_pointer_target<BackendData: Backend>(&self) -> &dyn PointerTarget<AnvilState<BackendData>> {
        match self {
            Self::WlSurface(w) => w,
            Self::SSD(w) => w,
        }
    }

    fn inner_touch_target<BackendData: Backend>(&self) -> &dyn TouchTarget<AnvilState<BackendData>> {
        match self {
            Self::WlSurface(w) => w,
            Self::SSD(w) => w,
        }
    }

    fn inner_tablet_tool_target<BackendData: Backend>(&self) -> &dyn TabletToolTarget<AnvilState<BackendData>> {
        match self {
            Self::WlSurface(w) => w,
            Self::SSD(w) => w,
        }
    }
}

impl<BackendData: Backend> PointerTarget<AnvilState<BackendData>> for PointerFocusTarget {
    fn enter(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &MotionEvent) {
        // The wheel may have turned while no surface had focus.
        data.wheel_axes = Default::default();
        let moved = data.moving_pointer == Some(event.serial);
        if !moved && let Self::WlSurface(surface) = self {
            entry::stationary(surface, event.serial);
        }
        self.inner_pointer_target().enter(seat, data, event);
        // Older Olo clients recognise a deliberate entry by a motion at
        // the same position immediately after enter.
        if moved && matches!(self, Self::WlSurface(_)) {
            self.inner_pointer_target().motion(seat, data, event);
        }
    }
    fn motion(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &MotionEvent) {
        self.inner_pointer_target().motion(seat, data, event)
    }
    fn relative_motion(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &RelativeMotionEvent) {
        self.inner_pointer_target().relative_motion(seat, data, event)
    }
    fn button(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &ButtonEvent) {
        if event.state == smithay::backend::input::ButtonState::Pressed
            && data.popup_grab.is_some()
            && let Self::WlSurface(surface) = self
            && smithay::wayland::compositor::get_role(surface) == Some(smithay::wayland::shell::xdg::XDG_POPUP_ROLE)
            && let Some(client) = surface.client()
        {
            data.menus.press(client.id(), event.serial);
        }
        self.inner_pointer_target().button(seat, data, event)
    }
    fn axis(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, frame: AxisFrame) {
        // Scrolled as far as in Olo's own apps, whatever draws it; a
        // glide, to Olo's apps, as one (`pace.rs`).
        let frame = match self {
            Self::WlSurface(w) => match w.client().and_then(|c| crate::state::client_pid(&c, &data.display_handle)) {
                Some(pid) => {
                    let toolkit = crate::scroll::toolkit(pid);
                    // (GTK 3 scrolls by its scrolled area's height: the
                    // window's is as near as can be seen from here.)
                    let height = (toolkit == crate::scroll::Toolkit::Gtk3)
                        .then(|| {
                            let mut root = w.clone();
                            while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
                                root = parent;
                            }
                            data.window_for_surface(&root).map(|win| smithay::desktop::space::SpaceElement::geometry(&win).size.h)
                        })
                        .flatten();
                    let mut frame = crate::scroll::adjust_for_surface(frame, toolkit, height, &mut data.wheel_axes);
                    // (What a wheel's notch became, for `Reply::Frames`.)
                    if matches!(frame.source, Some(smithay::backend::input::AxisSource::Wheel | smithay::backend::input::AxisSource::WheelTilt))
                        && let Some((n, _)) = data.last_wheel.as_mut()
                    {
                        let vertical = frame.axis.1 != 0.0;
                        n.sent_value = if vertical { frame.axis.1 } else { frame.axis.0 };
                        n.sent_v120 = frame.v120.map_or(0, |(h, v)| if vertical { v } else { h });
                        n.toolkit = crate::scroll::name(toolkit).to_owned();
                    }
                    if toolkit == crate::scroll::Toolkit::Olo && data.pacer.sending_glide {
                        frame.source = Some(smithay::backend::input::AxisSource::Continuous);
                    }
                    frame
                }
                None => frame,
            },
            _ => frame,
        };
        self.inner_pointer_target().axis(seat, data, frame)
    }
    fn frame(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>) {
        self.inner_pointer_target().frame(seat, data)
    }
    fn leave(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, serial: Serial, time: InputTime) {
        // A fraction of a wheel turn belongs to the surface that received it.
        data.wheel_axes = Default::default();
        self.inner_pointer_target().leave(seat, data, serial, time)
    }
    fn gesture_swipe_begin(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GestureSwipeBeginEvent) {
        self.inner_pointer_target().gesture_swipe_begin(seat, data, event)
    }
    fn gesture_swipe_update(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GestureSwipeUpdateEvent) {
        self.inner_pointer_target().gesture_swipe_update(seat, data, event)
    }
    fn gesture_swipe_end(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GestureSwipeEndEvent) {
        self.inner_pointer_target().gesture_swipe_end(seat, data, event)
    }
    fn gesture_pinch_begin(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GesturePinchBeginEvent) {
        self.inner_pointer_target().gesture_pinch_begin(seat, data, event)
    }
    fn gesture_pinch_update(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GesturePinchUpdateEvent) {
        self.inner_pointer_target().gesture_pinch_update(seat, data, event)
    }
    fn gesture_pinch_end(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GesturePinchEndEvent) {
        self.inner_pointer_target().gesture_pinch_end(seat, data, event)
    }
    fn gesture_hold_begin(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GestureHoldBeginEvent) {
        self.inner_pointer_target().gesture_hold_begin(seat, data, event)
    }
    fn gesture_hold_end(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &GestureHoldEndEvent) {
        self.inner_pointer_target().gesture_hold_end(seat, data, event)
    }
}

impl<BackendData: Backend> KeyboardTarget<AnvilState<BackendData>> for KeyboardFocusTarget {
    // Nothing said to a surface that's gone: a client that ended (crashed)
    // with the keyboard on one of its layer surfaces has it taken while
    // that surface is being destroyed, and wl_keyboard.leave naming it
    // panicked in Wayland's destructor, where nothing can unwind, so
    // app_server aborted with it (Deskbar's crash took the session's
    // screen black, Ben, 2026-11-09).
    fn enter(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        if self.alive()
            && let Some(target) = self.inner_keyboard_target()
        {
            target.enter(seat, data, keys, serial)
        }
    }
    fn leave(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, serial: Serial) {
        data.screen_fill_cancel();
        if self.alive()
            && let Some(target) = self.inner_keyboard_target()
        {
            target.leave(seat, data, serial)
        }
    }
    fn key(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, key: KeysymHandle<'_>, state: KeyState, serial: Serial, time: InputTime) {
        if state == KeyState::Pressed
            && let Self::Popup(popup) = self
            && let Some(client) = popup.wl_surface().client()
        {
            data.menus.press(client.id(), serial);
        }
        if let Some(target) = self.inner_keyboard_target() {
            // Only the final recipient of a forwarded command press gets
            // its modifiers. The keyboard event itself stays unchanged.
            if state == KeyState::Pressed
                && data.keymap.command_held()
                && !data.keymap.captured()
                && let Self::Window(window) = self
                && !key.modified_sym().is_modifier_key()
                && let Some(code) = key.raw_code().raw().checked_sub(8)
                && data.keymap.is_held(&[code])
                && window.alive()
                && matches!(WindowElement(window.clone()).app_id().as_str(), "olo.terminal" | "olo.rex")
                && let Some(surface) = window.wl_surface()
            {
                crate::chord::cancel::terminal_command(&surface, serial.into(), code, data.keymap.chord_now(0));
            }
            target.key(seat, data, key, state, serial, time)
        }
    }
    fn modifiers(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, modifiers: ModifiersState, serial: Serial) {
        if let Some(target) = self.inner_keyboard_target() {
            target.modifiers(seat, data, modifiers, serial)
        }
    }
}

impl<BackendData: Backend> TouchTarget<AnvilState<BackendData>> for PointerFocusTarget {
    fn down(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::DownEvent) {
        self.inner_touch_target().down(seat, data, event)
    }

    fn up(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::UpEvent) {
        self.inner_touch_target().up(seat, data, event)
    }

    fn motion(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::MotionEvent) {
        self.inner_touch_target().motion(seat, data, event)
    }

    fn frame(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, marker: FrameMarker) {
        self.inner_touch_target().frame(seat, data, marker)
    }

    fn cancel(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, marker: FrameMarker) {
        self.inner_touch_target().cancel(seat, data, marker)
    }

    fn shape(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::ShapeEvent) {
        self.inner_touch_target().shape(seat, data, event)
    }

    fn orientation(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, event: &smithay::input::touch::OrientationEvent) {
        self.inner_touch_target().orientation(seat, data, event)
    }

    fn last_frame(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>) -> Option<FrameMarker> {
        self.inner_touch_target().last_frame(seat, data)
    }
}

impl<BackendData: Backend> TabletToolTarget<AnvilState<BackendData>> for PointerFocusTarget {
    fn proximity_in(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        tablet: &smithay::input::tablet::Tablet,
        serial: Serial,
    ) {
        self.inner_tablet_tool_target().proximity_in(seat, data, tool_descriptor, tablet, serial);
    }

    fn proximity_out(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, tool_descriptor: &smithay::backend::input::TabletToolDescriptor) {
        self.inner_tablet_tool_target().proximity_out(seat, data, tool_descriptor);
    }

    fn down(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::DownEvent,
    ) {
        // (A pen tip going down is a press on what the pen is over: its
        // window is in use. The mouse pointer can be on another window.)
        data.press_reached(self);
        self.inner_tablet_tool_target().down(seat, data, tool_descriptor, event);
    }

    fn up(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::UpEvent,
    ) {
        self.inner_tablet_tool_target().up(seat, data, tool_descriptor, event);
    }

    fn motion(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::MotionEvent,
    ) {
        self.inner_tablet_tool_target().motion(seat, data, tool_descriptor, event);
    }

    fn button(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::ButtonEvent,
    ) {
        self.inner_tablet_tool_target().button(seat, data, tool_descriptor, event);
    }

    fn axis(
        &self,
        seat: &Seat<AnvilState<BackendData>>,
        data: &mut AnvilState<BackendData>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        frame: smithay::input::tablet::tool::AxisFrame,
    ) {
        self.inner_tablet_tool_target().axis(seat, data, tool_descriptor, frame);
    }

    fn frame(&self, seat: &Seat<AnvilState<BackendData>>, data: &mut AnvilState<BackendData>, tool_descriptor: &smithay::backend::input::TabletToolDescriptor, time: InputTime) {
        self.inner_tablet_tool_target().frame(seat, data, tool_descriptor, time);
    }
}

impl WaylandFocus for PointerFocusTarget {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            PointerFocusTarget::WlSurface(w) => w.wl_surface(),
            PointerFocusTarget::SSD(_) => None,
        }
    }
    #[inline]
    fn same_client_as(&self, object_id: &ObjectId) -> bool {
        match self {
            PointerFocusTarget::WlSurface(w) => w.same_client_as(object_id),
            PointerFocusTarget::SSD(w) => w.wl_surface().map(|surface| surface.same_client_as(object_id)).unwrap_or(false),
        }
    }
}

impl KeyboardFocusTarget {
    /// Whether the keyboard, here, is `window`'s: with the window itself,
    /// or with its frame for a window in a group of tabs. A menu is
    /// nobody's window, the menu of `window` too.
    pub fn is_of(&self, window: &WindowElement) -> bool {
        match self {
            KeyboardFocusTarget::Window(w) => *w == window.0,
            KeyboardFocusTarget::Bundle(w) => w == window,
            _ => false,
        }
    }
}

impl WaylandFocus for KeyboardFocusTarget {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            KeyboardFocusTarget::Window(w) => w.wl_surface(),
            KeyboardFocusTarget::Bundle(_) => None,
            KeyboardFocusTarget::LayerSurface(l) => Some(Cow::Borrowed(l.wl_surface())),
            KeyboardFocusTarget::Popup(p) => Some(Cow::Borrowed(p.wl_surface())),
            KeyboardFocusTarget::Surface(s) => Some(Cow::Borrowed(s)),
        }
    }
}

pub enum AnvilOfferData<S: Source> {
    Wayland(WlOfferData<S>),
}

impl<S: Source> OfferData for AnvilOfferData<S> {
    fn disable(&self) {
        match self {
            AnvilOfferData::Wayland(data) => data.disable(),
        }
    }

    fn drop(&self) {
        match self {
            AnvilOfferData::Wayland(data) => data.drop(),
        }
    }

    fn validated(&self) -> bool {
        match self {
            AnvilOfferData::Wayland(data) => data.validated(),
        }
    }
}

#[allow(unreachable_patterns)]
impl<BackendData: Backend> DndFocus<AnvilState<BackendData>> for PointerFocusTarget {
    type OfferData<S>
        = AnvilOfferData<S>
    where
        S: Source;

    fn enter<S: Source>(
        &self,
        data: &mut AnvilState<BackendData>,
        dh: &DisplayHandle,
        source: Arc<S>,
        seat: &Seat<AnvilState<BackendData>>,
        location: Point<f64, Logical>,
        serial: &Serial,
    ) -> Option<AnvilOfferData<S>> {
        match self {
            PointerFocusTarget::WlSurface(surface) => DndFocus::enter(surface, data, dh, source, seat, location, serial).map(AnvilOfferData::Wayland),
            _ => None,
        }
    }

    fn motion<S: Source>(&self, data: &mut AnvilState<BackendData>, offer: Option<&mut AnvilOfferData<S>>, seat: &Seat<AnvilState<BackendData>>, location: Point<f64, Logical>, time: InputTime) {
        if let PointerFocusTarget::WlSurface(surface) = self {
            let offer = offer.map(|AnvilOfferData::Wayland(offer)| offer);
            DndFocus::motion(surface, data, offer, seat, location, time)
        }
    }

    fn leave<S: Source>(&self, data: &mut AnvilState<BackendData>, offer: Option<&mut AnvilOfferData<S>>, seat: &Seat<AnvilState<BackendData>>) {
        if let PointerFocusTarget::WlSurface(surface) = self {
            let offer = offer.map(|AnvilOfferData::Wayland(offer)| offer);
            DndFocus::leave(surface, data, offer, seat)
        }
    }

    fn drop<S: Source>(&self, data: &mut AnvilState<BackendData>, offer: Option<&mut AnvilOfferData<S>>, seat: &Seat<AnvilState<BackendData>>) {
        if let PointerFocusTarget::WlSurface(surface) = self {
            let offer = offer.map(|AnvilOfferData::Wayland(offer)| offer);
            DndFocus::drop(surface, data, offer, seat)
        }
    }
}

impl From<WlSurface> for PointerFocusTarget {
    #[inline]
    fn from(value: WlSurface) -> Self {
        PointerFocusTarget::WlSurface(value)
    }
}

impl From<&WlSurface> for PointerFocusTarget {
    #[inline]
    fn from(value: &WlSurface) -> Self {
        PointerFocusTarget::from(value.clone())
    }
}

impl From<PopupKind> for PointerFocusTarget {
    #[inline]
    fn from(value: PopupKind) -> Self {
        PointerFocusTarget::from(value.wl_surface())
    }
}

impl From<WindowElement> for KeyboardFocusTarget {
    #[inline]
    fn from(w: WindowElement) -> Self {
        if w.frame_keyboard() { Self::Bundle(w) } else { Self::Window(w.0.clone()) }
    }
}

impl From<LayerSurface> for KeyboardFocusTarget {
    #[inline]
    fn from(l: LayerSurface) -> Self {
        KeyboardFocusTarget::LayerSurface(l)
    }
}

impl From<PopupKind> for KeyboardFocusTarget {
    #[inline]
    fn from(p: PopupKind) -> Self {
        KeyboardFocusTarget::Popup(p)
    }
}

impl From<KeyboardFocusTarget> for PointerFocusTarget {
    #[inline]
    fn from(value: KeyboardFocusTarget) -> Self {
        match value {
            KeyboardFocusTarget::Bundle(w) => PointerFocusTarget::SSD(SSD(w)),
            KeyboardFocusTarget::Window(w) => match w.underlying_surface() {
                WindowSurface::Wayland(w) => PointerFocusTarget::from(w.wl_surface()),
            },
            KeyboardFocusTarget::LayerSurface(surface) => PointerFocusTarget::from(surface.wl_surface()),
            KeyboardFocusTarget::Popup(popup) => PointerFocusTarget::from(popup.wl_surface()),
            KeyboardFocusTarget::Surface(s) => PointerFocusTarget::from(&s),
        }
    }
}

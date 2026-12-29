//! A tablet tool sends position, pressure and tip state in one frame.
//! Deliver each contact sample as a unit, even when the looper is busy.

use super::{MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectId, Pixels, PlatformInput, Point, WaylandClientStatePtr as Client, point, px};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child, globals::GlobalList, protocol::wl_seat::WlSeat};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2 as Manager, zwp_tablet_pad_group_v2 as group, zwp_tablet_pad_ring_v2 as ring, zwp_tablet_pad_strip_v2 as strip, zwp_tablet_pad_v2 as pad,
    zwp_tablet_seat_v2 as seat, zwp_tablet_tool_v2 as tool, zwp_tablet_v2 as tablet,
};

pub(super) fn bind(globals: &GlobalList, seat: &WlSeat, qh: &QueueHandle<Client>) {
    if let Ok(manager) = globals.bind::<Manager, _, _>(qh, 1..=1, ()) {
        manager.get_tablet_seat(seat, qh, ());
        manager.destroy();
    }
}

delegate_noop!(Client: ignore Manager);

impl Dispatch<seat::ZwpTabletSeatV2, ()> for Client {
    fn event(_: &mut Self, _: &seat::ZwpTabletSeatV2, event: seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let seat::Event::PadAdded { id } = event {
            id.destroy()
        }
    }

    event_created_child!(Client, seat::ZwpTabletSeatV2, [
        seat::EVT_TOOL_ADDED_OPCODE => (tool::ZwpTabletToolV2, ()),
        seat::EVT_TABLET_ADDED_OPCODE => (tablet::ZwpTabletV2, ()),
        seat::EVT_PAD_ADDED_OPCODE => (pad::ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<tablet::ZwpTabletV2, ()> for Client {
    fn event(_: &mut Self, tablet: &tablet::ZwpTabletV2, event: tablet::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let tablet::Event::Removed = event {
            tablet.destroy()
        }
    }
}

// Replies for a tablet pad's buttons can be queued before its destroy reaches the server.
impl Dispatch<pad::ZwpTabletPadV2, ()> for Client {
    fn event(_: &mut Self, _: &pad::ZwpTabletPadV2, event: pad::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let pad::Event::Group { pad_group } = event {
            pad_group.destroy()
        }
    }
    event_created_child!(Client,pad::ZwpTabletPadV2,[pad::EVT_GROUP_OPCODE => (group::ZwpTabletPadGroupV2, ())]);
}
impl Dispatch<group::ZwpTabletPadGroupV2, ()> for Client {
    fn event(_: &mut Self, _: &group::ZwpTabletPadGroupV2, event: group::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            group::Event::Ring { ring } => ring.destroy(),
            group::Event::Strip { strip } => strip.destroy(),
            _ => {}
        }
    }
    event_created_child!(Client,group::ZwpTabletPadGroupV2,[
        group::EVT_RING_OPCODE => (ring::ZwpTabletPadRingV2, ()),
        group::EVT_STRIP_OPCODE => (strip::ZwpTabletPadStripV2, ()),
    ]);
}
delegate_noop!(Client: ignore ring::ZwpTabletPadRingV2);
delegate_noop!(Client: ignore strip::ZwpTabletPadStripV2);

#[derive(Default)]
pub(super) struct Pen {
    surface: Option<ObjectId>,
    position: Option<Point<Pixels>>,
    pressure: Option<f32>,
    pub(super) down: bool,
    contact: bool,
    changed: bool,
    leaving: bool,
}

impl Dispatch<tool::ZwpTabletToolV2, ()> for Client {
    fn event(this: &mut Self, pen: &tool::ZwpTabletToolV2, event: tool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use tool::Event::*;
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let modifiers = state.modifiers;
        let t = state.pens.entry(pen.id()).or_default();
        let removed = matches!(event, Removed);
        match event {
            ProximityIn { surface, .. } => *t = Pen { surface: Some(surface.id()), ..Default::default() },
            Motion { x, y } => {
                t.position = Some(point(px(x as f32), px(y as f32)));
                t.changed = true;
            }
            Pressure { pressure } => {
                t.pressure = Some(pressure.min(65535) as f32 / 65535.);
                t.changed = true;
            }
            Down { .. } => t.contact = true,
            Up => t.contact = false,
            ProximityOut => {
                t.leaving = true;
                t.contact = false;
            }
            Frame { .. } | Removed => {
                if removed {
                    t.contact = false;
                    pen.destroy();
                }
                let button = MouseButton::Left;
                let sample = t.position.zip(t.surface.clone()).and_then(|(position, target)| {
                    let input = match (t.down, t.contact) {
                        (false, true) => PlatformInput::MouseDown(MouseDownEvent { button, position, modifiers, click_count: 1, first_mouse: false }),
                        (true, false) => PlatformInput::MouseUp(MouseUpEvent { button, position, modifiers, click_count: 1 }),
                        (true, true) if t.changed => PlatformInput::MouseMove(MouseMoveEvent { position, modifiers, pressed_button: Some(button) }),
                        _ => return None,
                    };
                    Some((target, input, t.pressure))
                });
                t.down = t.contact && t.position.is_some();
                t.changed = false;
                if t.leaving || removed {
                    state.pens.remove(&pen.id());
                }
                if let Some((target, event, pressure)) = sample
                    && let Some(window) = state.windows.get(&target).cloned()
                {
                    drop(state);
                    window.handle_device_input(event, Some(crate::platform::InputDetail::Pen(pressure)));
                }
            }
            _ => {}
        }
    }
}

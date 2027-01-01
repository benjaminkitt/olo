use olo_kit::{
    Cx, Element, InteractiveElement as _, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection,
    Pixels, Point, ScrollWheelEvent, TextInputEvent, TextPurpose, WindowCx, keys, px,
};
use olo_rdp_client::Input;

use super::{RemoteSurface, dimensions};

#[derive(Default)]
pub(super) struct Held {
    hovered: bool,
    at: (u16, u16),
    buttons: Vec<u32>,
    keys: Vec<u32>,
    modifiers: Modifiers,
    caps_lock: bool,
    wheel: [f32; 2],
}

fn button_code(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Navigate(NavigationDirection::Back) => 0x113,
        MouseButton::Navigate(NavigationDirection::Forward) => 0x114,
    }
}

impl RemoteSurface {
    /// Call when the host window loses activation or hides this desktop.
    /// The view handles focus changes inside the window itself.
    pub fn release_input(&mut self, cx: &mut Cx<Self>) {
        let (x, y) = self.input.at;
        for button in self.input.buttons.drain(..) {
            cx.emit(Input::Button { x, y, button, pressed: false });
        }
        for key in self.input.keys.drain(..).rev() {
            cx.emit(Input::Key { key, pressed: false });
        }
        self.modifiers(Modifiers::default(), cx);
        self.input.wheel = [0.; 2];
    }

    fn modifiers(&mut self, now: Modifiers, cx: &mut Cx<Self>) {
        let was = std::mem::replace(&mut self.input.modifiers, now);
        for (key, previous, pressed) in [(29, was.control, now.control), (42, was.shift, now.shift), (56, was.alt, now.alt), (125, was.platform, now.platform)] {
            if pressed != previous {
                cx.emit(Input::Key { key, pressed });
            }
        }
    }

    fn coordinates(&self, at: Point<Pixels>, dragging: bool, cx: &WindowCx) -> Option<(u16, u16)> {
        let pic = self.picture.get()?;
        let origin = cx.listener_bounds().origin + pic.origin;
        let (w, h) = dimensions(self.frame.as_ref()?);
        let scale = cx.scale_factor();
        let axis = |p: Pixels, start: Pixels, length: Pixels, count: u32| {
            // Use the same half-open device pixels as the kit's hit test.
            // On a fractional scale, multiplying an edge back can round down.
            let edge = (f32::from(p) * scale).round();
            let pixel = if f32::from(p) < edge / scale { edge - 1. } else { edge };
            let offset = pixel - (f32::from(start) * scale).round();
            let shown = (f32::from(length) * scale).round();
            if !dragging && !(0. ..shown).contains(&offset) {
                return None;
            }
            // Keep the far edge reachable even when the desktop is reduced.
            Some(if offset >= shown - 1. { (count - 1) as u16 } else { (offset.max(0.) * count as f32 / shown) as u16 })
        };
        Some((axis(at.x, origin.x, pic.size.width, w)?, axis(at.y, origin.y, pic.size.height, h)?))
    }

    pub(super) fn pointer(canvas: Element, cx: &Cx<Self>) -> Element {
        canvas
            .hears_motion()
            .on_hover(cx.listener(|v, over: &bool, _| v.input.hovered = *over))
            .on_drag_move(cx.listener(|v, e: &MouseMoveEvent, cx| {
                let dragging = !v.input.buttons.is_empty();
                if (dragging || v.input.hovered)
                    && let Some((x, y)) = v.coordinates(e.position, dragging, cx)
                {
                    v.input.at = (x, y);
                    cx.emit(Input::Pointer { x, y });
                }
            }))
            .on_any_mouse_down(cx.listener(|v, e: &MouseDownEvent, cx| {
                let Some((x, y)) = v.coordinates(e.position, false, cx) else { return };
                let button = button_code(e.button);
                v.modifiers(e.modifiers, cx);
                v.input.at = (x, y);
                if !v.input.buttons.contains(&button) {
                    v.input.buttons.push(button);
                    cx.emit(Input::Button { x, y, button, pressed: true });
                }
                cx.prevent_default();
                cx.stop_propagation();
            }))
            .on_window_mouse_up(cx.listener(|v, e: &MouseUpEvent, cx| {
                let button = button_code(e.button);
                let Some(i) = v.input.buttons.iter().position(|b| *b == button) else { return };
                v.input.buttons.swap_remove(i);
                let (x, y) = v.coordinates(e.position, true, cx).unwrap_or(v.input.at);
                v.input.at = (x, y);
                cx.emit(Input::Button { x, y, button, pressed: false });
            }))
            .on_wheel_turn(cx.listener(|v, e: &ScrollWheelEvent, cx| {
                let Some((x, y)) = v.coordinates(e.position, false, cx) else { return };
                // Forward one RDP notch per three lines. Keep fractions
                // across touchpad events and high-resolution wheel turns.
                let delta = e.delta.pixel_delta(px(olo_kit::WHEEL_NOTCH / 3.));
                let mut units = |d: Pixels, axis: usize| {
                    let total = v.input.wheel[axis] - f32::from(d) * (120. / olo_kit::WHEEL_NOTCH);
                    v.input.wheel[axis] = total - total.round();
                    total.round() as i16
                };
                let (dx, dy) = (units(delta.x, 0), units(delta.y, 1));
                if dx != 0 || dy != 0 {
                    v.input.at = (x, y);
                    cx.emit(Input::Wheel { x, y, dx, dy });
                }
                cx.stop_propagation();
            }))
    }

    pub(super) fn keyboard(root: Element, cx: &Cx<Self>) -> Element {
        root.on_modifiers_changed(cx.listener(|v, e: &ModifiersChangedEvent, cx| {
            if v.takes_keys(cx) {
                v.modifiers(e.modifiers, cx);
                if v.input.caps_lock != e.capslock.on {
                    v.input.caps_lock = e.capslock.on;
                    for pressed in [true, false] {
                        cx.emit(Input::Key { key: 58, pressed });
                    }
                }
            }
        }))
        .on_key_down(cx.listener(|v, e: &KeyDownEvent, cx| v.key(&e.keystroke, true, e.is_held, cx)))
        .on_key_up(cx.listener(|v, e: &KeyUpEvent, cx| v.key(&e.keystroke, false, false, cx)))
        .text_purpose(TextPurpose::Terminal)
        .on_text_input(cx.listener(|v, e: &TextInputEvent, cx| {
            if v.takes_keys(cx)
                && let TextInputEvent::Insert(text) = e
            {
                send_text(text, cx);
            }
        }))
    }

    fn takes_keys(&mut self, cx: &mut Cx<Self>) -> bool {
        if !cx.is_focused() {
            return false;
        }
        cx.stop_propagation();
        // The desktop keeps focus during a resize. Wait for its first picture before sending keystrokes.
        if self.view_only || self.picture.get().is_none() {
            self.release_input(cx);
            return false;
        }
        true
    }

    fn key(&mut self, k: &Keystroke, pressed: bool, repeat: bool, cx: &mut Cx<Self>) {
        if !self.takes_keys(cx) {
            return;
        }
        let (base, shifted) = keys::unshifted(&k.key);
        let physical = cx.physical_keycode();
        let key = physical.unwrap_or_else(|| if base == "insert" { 110 } else { keys::evdev(base) });
        // Repeats carry the modifiers of the first press. The kit also
        // folds Shift into punctuation and digits. A French keyboard
        // needs Shift for the number row even when the symbol is "1".
        if !repeat {
            let mut modifiers = k.modifiers;
            let symbol = physical.is_some() && k.key.chars().count() == 1 && !k.key.chars().any(char::is_alphabetic);
            modifiers.shift |= (shifted || symbol) && self.input.modifiers.shift;
            self.modifiers(modifiers, cx);
        }
        let down = self.input.keys.iter().position(|held| *held == key);
        if !pressed {
            if let Some(i) = down {
                self.input.keys.remove(i);
                cx.emit(Input::Key { key, pressed });
            }
            return;
        }
        if k.composing {
            return;
        }
        let m = self.input.modifiers;
        if !m.control && !m.alt && !m.platform {
            let text = k.key_char.as_deref().unwrap_or(&k.key);
            // Wayland can deliver a single committed letter as a key down
            // without a matching release. Preserve its case and release it here.
            let commit = physical.is_none() && k.key_char.is_some() && !text.chars().any(char::is_control);
            if commit || !text.is_ascii() || (key == 0 || shifted && !m.shift) && text.chars().count() == 1 {
                send_text(text, cx);
                return;
            }
        }
        if key != 0 && (!repeat || down.is_some()) {
            if down.is_none() {
                self.input.keys.push(key);
            }
            cx.emit(Input::Key { key, pressed });
        }
    }
}

fn send_text(text: &str, cx: &mut Cx<RemoteSurface>) {
    for ch in text.chars() {
        for pressed in [true, false] {
            cx.emit(Input::Character { ch, pressed });
        }
    }
}

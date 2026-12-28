//! A control the pointer can use: what BeOS's controls share. Its node
//! in the window's tree keeps whether the pointer is over it and
//! whether it's held down on it; it draws itself through a closure told
//! those, and is drawn again, alone, when one of them changes. It takes
//! a click (the press and release both on it) and says what it is to
//! agents. A focusable one ([`Control::focusable`]) is in the window's
//! tab order: Tab and ⇧Tab move the keyboard to it, it draws itself
//! focused (BeOS underlines the label in the navigation colour), and
//! Space clicks it.

use std::{
    hash::{Hash, Hasher},
    rc::Rc,
};

use olo_interface::{Bounds, ClickEvent, CursorStyle, Element, ElementId, InteractiveElement as _, IntoElement, Painter, Pixels, SharedString, Styled as _, WindowCx, control_canvas, px, relative};

pub use olo_interface::{ControlState, DISABLED_OPACITY};

// Sliders and scroll bars keep more than a pressed appearance. Only
// the control tracking the primary button needs a cancellation callback.
#[derive(Clone, Copy)]
struct Tracking {
    node: olo_interface::NodeRef,
    cancel: fn(&mut WindowCx),
}

pub(super) fn track_pointer(cx: &mut WindowCx, cancel: fn(&mut WindowCx)) {
    if let Some(node) = cx.listener_node() {
        *cx.window_state::<Option<Tracking>>() = Some(Tracking { node, cancel });
    }
}

pub(super) fn end_tracking(cx: &mut WindowCx) {
    let node = cx.listener_node();
    cx.window_state::<Option<Tracking>>().take_if(|held| Some(held.node) == node);
}

/// Wait for a held button, slider or scroll bar before replacing controls.
pub fn pointer_held(cx: &mut WindowCx) -> bool {
    if cx.presses_held() != 0 {
        return true;
    }
    let Some(held) = *cx.window_state::<Option<Tracking>>() else { return false };
    let mut present = false;
    cx.with_node(held.node, |_| present = true);
    present
}

/// The window lost the release. Stop tracking without clicking, moving
/// the thumb or asking an arrow to scroll again.
pub fn cancel_pointer(cx: &mut WindowCx) {
    cx.release_presses();
    if let Some(held) = cx.window_state::<Option<Tracking>>().take() {
        cx.with_node(held.node, held.cancel);
    }
}

type Paint = Rc<dyn Fn(&mut Painter, Bounds<Pixels>, ControlState)>;
type OnClick = Rc<dyn Fn(&ClickEvent, &mut WindowCx)>;

pub struct Control {
    id: ElementId,
    width: Pixels,
    height: Pixels,
    enabled: bool,
    paint: Paint,
    paint_key: Option<u64>,
    on_click: Option<OnClick>,
    node: Option<(&'static str, SharedString, Option<bool>)>,
    /// What agents read as its value (a menu's choice).
    value: Option<SharedString>,
    /// The pointing hand over it (a link), not the arrow.
    pointing: bool,
    focusable: bool,
    /// Return clicks it, from anywhere in the window (a default button).
    default: bool,
    /// No wider than what it's in (`shrinks`).
    shrinks: bool,
    /// What its tip says, once the pointer has rested on it.
    tip: Option<SharedString>,
    /// Not enabled, it draws its own look for that, unfaded
    /// (`Control::unfaded`).
    unfaded: bool,
    /// What it shows at rest, in from its sides (`Control::agent_inset`).
    agent_inset: (f32, f32),
    /// As big as what holds it, over what else that holds (`Control::fills`).
    fills: bool,
}

/// A control `width` by `height`, drawn by `paint`.
pub fn control(id: impl Into<ElementId>, width: f32, height: f32, paint: impl Fn(&mut Painter, Bounds<Pixels>, ControlState) + 'static) -> Control {
    Control {
        id: id.into(),
        width: px(width),
        height: px(height),
        enabled: true,
        paint: Rc::new(paint),
        paint_key: None,
        on_click: None,
        node: None,
        value: None,
        pointing: false,
        focusable: false,
        default: false,
        shrinks: false,
        tip: None,
        unfaded: false,
        agent_inset: (0.0, 0.0),
        fills: false,
    }
}

impl Control {
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    /// Takes a click (where the control is: `WindowCx::listener_bounds`).
    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut WindowCx) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }

    /// Everything its look depends on, besides how the pointer and the
    /// keyboard stand to it (its label, whether it's checked): while
    /// that's the same it isn't drawn again when what holds it says
    /// what it shows again.
    pub fn look(mut self, look: impl Hash) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        look.hash(&mut hasher);
        self.paint_key = Some(hasher.finish());
        self
    }

    /// In the window's tab order, Space clicking it while it has the
    /// keyboard (not while it can't be used).
    pub fn focusable(mut self) -> Self {
        self.focusable = true;
        self
    }

    /// Return clicks it from anywhere in its window, when what has the
    /// keyboard doesn't take Return itself (a text field's Return is its
    /// own): BeOS's default button.
    pub fn default_key(mut self) -> Self {
        self.default = true;
        self
    }

    /// What agents read it as: its role ("Button"), its name, and whether
    /// it's checked (check boxes, radio buttons).
    pub fn agent(mut self, role: &'static str, name: impl Into<SharedString>, checked: Option<bool>) -> Self {
        self.node = Some((role, crate::words::of_name(name), checked));
        self
    }

    /// [`Control::agent`] with a value (a filter menu: "Program", "Any").
    pub fn agent_value(mut self, role: &'static str, name: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        self.node = Some((role, crate::words::of_name(name), None));
        self.value = Some(value.into());
        self
    }

    /// Whether agents read it as checked or open, after [`Control::agent_value`] (a
    /// card that says what it holds and opens as it is pressed).
    pub fn agent_checked(mut self, on: bool) -> Self {
        if let Some((_, _, checked)) = &mut self.node {
            *checked = Some(on);
        }
        self
    }

    /// A tip saying `text`, once the pointer has rested on it (a tool's
    /// name and keys).
    pub fn tip(mut self, text: impl Into<SharedString>) -> Self {
        self.tip = Some(crate::words::of(text));
        self
    }

    /// The pointing hand over it (a link), not the arrow.
    pub fn pointing(mut self) -> Self {
        self.pointing = true;
        self
    }

    /// Not enabled, it says so by its own drawing (a button working on
    /// its job, `Button::working`), not faded as other controls are.
    pub fn unfaded(mut self) -> Self {
        self.unfaded = true;
        self
    }

    /// Its width at most what it's in: narrower, its paint draws what
    /// fits (a menu field's long choice cut short; the layout lint found
    /// Sound's and Display's run out of their windows).
    pub fn shrinks(mut self) -> Self {
        self.shrinks = true;
        self
    }

    /// Agents (and the layout lint) read it as what it shows at rest,
    /// `left` and `right` points in from where it takes clicks: a flat
    /// button's words or mark, its face reaching past them
    /// (`InteractiveElement::agent_inset`).
    /// As big as what holds it, laid over what else that holds, whatever
    /// its own size: a control drawn beside words the layout sets
    /// (`CheckBox::wrap`'s, a paragraph that wraps), which takes clicks on
    /// them as on itself.
    pub fn fills(mut self) -> Self {
        self.fills = true;
        self
    }

    pub fn agent_inset(mut self, left: f32, right: f32) -> Self {
        self.agent_inset = (left, right);
        self
    }
}

impl IntoElement for Control {
    fn into_element(self) -> Element {
        let paint = self.paint;
        let tip_key = self.id.clone();
        // One that can't be used is drawn as it is when it can, and faded
        // (the element's doing, `DISABLED_OPACITY`): dimmed once. Told it
        // was disabled, every control also chose the disabled text's
        // colour for its words and its mark, and those were dimmed twice
        // (a disabled check box's label at 1.6 to 1 on the panel, fainter
        // than the disabled label of the slider beside it, which dims
        // itself: both reviewers, 2026-11-20). One that draws its own
        // look for it (`unfaded`) is told, and isn't faded.
        let as_enabled = !self.enabled && !self.unfaded;
        let element =
            control_canvas(move |g, bounds, state| paint(g, bounds, if as_enabled { ControlState { enabled: true, hovered: false, pressed: false, focused: false } } else { state })).id(self.id);
        let element = if self.fills { element.absolute().inset_0() } else { element.w(self.width).h(self.height).flex_shrink_0() };
        let mut element = element
            .disabled(!self.enabled)
            // (Come under a still pointer since a click there, it isn't
            // that click's second press: `InteractiveElement::guards_clicks`.)
            .guards_clicks();
        if self.unfaded {
            element = element.unfaded();
        }
        if let Some(key) = self.paint_key {
            element = element.paint_key(key);
        }
        if self.shrinks {
            // (Narrower in a row, never shorter in a squeezed column: too
            // little room overflows, where the layout lint sees it.)
            element = element.flex_shrink().max_w(relative(1.0)).min_h(self.height);
        }
        if self.enabled {
            element = element.cursor(if self.pointing { CursorStyle::PointingHand } else { CursorStyle::Arrow });
            if self.focusable {
                element = element.tab_stop();
            }
            if self.default && self.on_click.is_some() {
                element = element.default_key();
            }
        }
        if let Some((role, name, checked)) = self.node {
            element = element.agent(role, name).agent_checked(checked).agent_clickable(true).agent_inset(self.agent_inset.0, self.agent_inset.1);
            if let Some(value) = self.value {
                element = element.agent_value(value);
            }
        }
        if let Some(f) = self.on_click {
            // A primary click or the keyboard's (Space, Return for a
            // default button): a right press and release is a context
            // menu's, never a press of the button under it (Notifications'
            // buttons had heard one as a click: `ClickEvent::standard_click`,
            // now every control's).
            element = element.on_click(move |event, cx| {
                if event.standard_click() {
                    f(event, cx)
                }
            });
        }
        if let Some(text) = self.tip {
            element = crate::tip::on(element, format!("{tip_key:?}"), text);
        }
        element
    }
}

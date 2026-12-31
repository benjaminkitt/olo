//! BTextControl: an optional label and a sunken well holding a
//! [`TextField`], its text on the label's baseline; the well's inner line
//! turns the keyboard's colour while the field has it, and a click
//! anywhere in the well gives it the keyboard.

use std::hash::{Hash as _, Hasher as _};

use olo_interface::{Child, Element, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, SharedString, Styled as _, ViewRef, WindowCx, canvas, control_canvas, div, px};
use olo_kit_base::metrics as m;

use super::text_field::TextField;
use crate::{style, theme};

pub struct TextControl {
    field: ViewRef<TextField>,
    holds: Element,
    /// (As the field stood when its owner's `body` ran: an owner that
    /// turns its field off or on says so, `cx.notify()`.)
    enabled: bool,
    active: bool,
    label: Option<SharedString>,
    divider: Option<f32>,
    width: Option<f32>,
    error: bool,
    inset: f32,
}

impl TextControl {
    pub fn new(cx: &WindowCx, field: &Child<TextField>) -> TextControl {
        // Keep the inset a whole number of device pixels from the frame,
        // as in MenuField. A half pixel in each can otherwise cancel in
        // the text box and add in the menu next to it.
        let scale = cx.scale_factor();
        let inset = (m::TEXT_INSET * scale).round() / scale;
        TextControl { field: field.downgrade(), holds: field.element(), enabled: field.read(cx).enabled(), active: cx.is_window_active(), label: None, divider: None, width: None, error: false, inset }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(crate::words::of(label));
        self
    }

    /// Where the well begins, from the control's left edge.
    pub fn divider(mut self, x: f32) -> Self {
        self.divider = Some(x);
        self
    }

    pub fn width(mut self, w: f32) -> Self {
        self.width = Some(w);
        self
    }

    /// What it holds is wrong (a name taken): the well's inner line in
    /// the error's red, the keyboard's or not, while an
    /// [`inline_error`](super::inline_error) under it says why
    /// ([`TextControl::label_room`] in, so its words start under the
    /// field's). Taken away as the words change, with the error.
    pub fn error(mut self, on: bool) -> Self {
        self.error = on;
        self
    }

    /// Where the well of a control labelled `label` begins (its label and
    /// `LABEL_GAP`): what goes under the field and with it (an inline
    /// error) starts there.
    pub fn label_room(label: &str) -> f32 {
        f32::from(style::text_width(crate::words::of_text(label), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + m::LABEL_GAP
    }
}

impl IntoElement for TextControl {
    fn into_element(self) -> Element {
        let font = style::ui_font(FontWeight::NORMAL);
        // (At the least where it was told, as a menu field's: a wider label
        // pushes the field over.)
        let divider = self.label.as_ref().map(|l| {
            let own = f32::from(style::text_width(l.clone(), style::PLAIN_SIZE, font)).ceil() + m::LABEL_GAP;
            self.divider.map_or(own, |d| d.max(own))
        });
        // A field that can't be used (`TextField::set_enabled(false)`):
        // its label and well faded.
        let enabled = self.enabled;
        let mut row = div().relative().h(px(m::CONTROL_HEIGHT)).flex_shrink_0();
        row = match self.width {
            Some(w) => row.w(px(w)),
            None => row.w_full(),
        };
        if let Some(label) = self.label.clone() {
            let mut key = std::collections::hash_map::DefaultHasher::new();
            (&label, enabled).hash(&mut key);
            row = row.child(
                canvas(move |g, b| {
                    let p = theme::palette();
                    let ink = if enabled { style::c(p.panel_text) } else { style::disabled_text(&p) };
                    style::label(g, b.left(), b.center().y, style::Align::Left, label.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink);
                })
                .paint_key(key.finish())
                .absolute()
                .inset_0(),
            );
        }
        let (field, error, active) = (self.field, self.error, self.active);
        // The well: drawn again, alone, when the keyboard comes to its
        // field or leaves it.
        let well = control_canvas(move |g, b, state| {
            let p = theme::palette();
            let fill = if enabled { style::c(p.document_background) } else { style::c(p.panel_background) };
            // (The field is seen by its frame: the review's gaps.)
            crate::review::frame(g, b);
            style::fill_rect(g, style::inset(g, b, 2.0), fill);
            let wrong = style::c(olo_theme::readable(p.failure, p.panel_background, 3.0));
            let focused = active && state.focused;
            let ring = if error && enabled { Some(wrong) } else { focused.then(|| style::c(p.keyboard_navigation)) };
            g.with_element_opacity((!enabled).then_some(super::control::DISABLED_OPACITY), |g| style::sunken_ringed(g, b, &p, ring));
            // Wrong and with the keyboard: both of the well's lines in the
            // error's red, a ring two lines (points, in whole device pixels)
            // wide from the field's own edge, where the keyboard's ring and
            // the bevel round it stand on a field that's right: so the
            // keyboard is seen on it too (the error's line took the place of
            // the keyboard's, and a focused field looked as one without it),
            // and its edges, its inside and its words stay where they are.
            // (Drawn inside the ring as well, three lines more, it was a
            // heavy red box that ate the words' room: Opus's and Neon's
            // looks, 2026-11-29.)
            if error && enabled && focused {
                style::frame_rect(g, b, wrong);
            }
        })
        .paint_key(enabled as u64 | (error as u64) << 1 | (active as u64) << 2)
        .focus_within()
        .absolute()
        .left(px(divider.unwrap_or(0.0)))
        .right(px(0.0))
        .top(px(0.0))
        .bottom(px(0.0))
        .on_mouse_down(MouseButton::Left, move |_, cx| {
            if enabled {
                field.focus(cx);
            }
        })
        .child(div().absolute().left(px(self.inset)).right(px(self.inset)).top(px(0.0)).bottom(px(0.0)).child(self.holds));
        let well = match self.label {
            Some(label) => {
                let name = crate::words::label_name(&label);
                well.agent_field_label(if name == label.as_str() { label } else { name.to_owned().into() })
            }
            None => well,
        };
        row.child(well)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cx, View, WindowOptions, lint, open_window, review, widgets::MenuField};

    #[test]
    fn a_field_inherits_its_current_label_and_keeps_its_own_name_and_privacy() {
        struct Form {
            label: &'static str,
            address: Child<TextField>,
            password: Child<TextField>,
        }
        impl View for Form {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                div().flex().flex_col().child(TextControl::new(cx, &self.address).label(self.label)).child(TextControl::new(cx, &self.password).label("Key"))
            }
        }
        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::new("Form", 320., 144.), |cx| Form {
            label: "Origin:",
            address: cx.new_view(|_| TextField::new().with_text("Canberra")),
            password: cx.new_view(|_| TextField::new().name("Vault key").password(true).secret(true).with_text("sample key")),
        });
        let check = |label| {
            let nodes = lint::drawn(&window, |cx| crate::agent::tree(cx).nodes);
            let fields: Vec<_> = nodes.iter().filter(|n| n.role.ends_with("Input")).map(|n| (n.role.as_str(), n.name.as_deref(), n.value.as_deref())).collect();
            assert_eq!(fields, [("TextInput", Some(label), Some("Canberra")), ("PasswordInput", Some("Vault key"), None)]);
        };
        check("Origin");
        window.update(|form, cx| {
            form.label = "Destination";
            form.password.update(cx, |field, cx| field.set_password(false, cx));
            cx.invalidate();
        });
        check("Destination");
        window.update(|form, cx| form.address.update(cx, |field, cx| field.set_unlabelled(true, cx)));
        assert!(lint::drawn(&window, |cx| crate::agent::tree(cx).nodes.iter().all(|n| n.role != "TextInput")));
        window.close();
    }

    #[test]
    fn only_the_field_with_the_keyboard_paints_a_ring_after_the_form_changes() {
        struct Login {
            fields: [Child<TextField>; 3],
            intro: bool,
        }

        impl View for Login {
            type Message = ();

            fn body(&mut self, cx: &mut Cx<Self>) -> Element {
                let mut form = div().flex().flex_col().gap(px(m::SPACING));
                if self.intro {
                    form = form.child("Remote Desktop").child("Enter the computer name.");
                }
                for field in &self.fields {
                    form = form.child(TextControl::new(cx, field));
                }
                form
            }
        }

        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::new("Login", 360., 220.), |cx| Login {
            fields: [cx.new_view(|_| TextField::new().name("Computer")), cx.new_view(|_| TextField::new().name("Username")), cx.new_view(|_| TextField::new().name("Password").password(true))],
            intro: true,
        });
        let activate = |active| {
            lint::drawn(&window, move |cx| cx.headless_active(active));
            lint::until_drawn(&window, "the login window to change activation", move |_, cx| cx.is_window_active() == active);
        };
        let check = |expected, ring| {
            let marked = lint::drawn(&window, |cx| {
                let ink = style::c(theme::palette().keyboard_navigation);
                let fills = review::drawn_fills(cx);
                // The ring spans the field. A caret with the same color does not.
                cx.agent_nodes()
                    .into_iter()
                    .filter(|n| n.role.ends_with("Input"))
                    .enumerate()
                    .filter_map(|(row, n)| {
                        let painted = fills.iter().any(|f| {
                            f.color == [ink.h, ink.s, ink.l, ink.a]
                                && f.rect.width() >= f32::from(n.bounds.size.width)
                                && (f32::from(n.bounds.top())..f32::from(n.bounds.bottom())).contains(&f.rect.center().y)
                        });
                        (n.focused || painted).then_some((row, n.focused, painted))
                    })
                    .collect::<Vec<_>>()
            });
            assert_eq!(marked, [(expected, true, ring)]);
        };
        activate(true);
        window.update(|form, cx| form.fields[0].focus(cx));
        check(0, true);
        // The Password row now sits where Computer was. Computer still has the keyboard.
        window.update(|form, cx| {
            form.intro = false;
            cx.invalidate();
        });
        check(0, true);
        let swap = || {
            window.update(|form, cx| {
                form.fields.swap(0, 2);
                cx.invalidate();
            });
        };
        swap();
        check(2, true);
        // Moving the focused row in a background window must leave every ring hidden.
        activate(false);
        swap();
        check(0, false);
        window.close();
    }

    struct Save(Child<TextField>, Option<f32>);
    impl View for Save {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let mut name = TextControl::new(cx, &self.0);
            let mut kind = MenuField::new("type", vec!["PNG image".into()], 0).width(240.);
            if let Some(divider) = self.1 {
                name = name.label("Name:").divider(divider);
                kind = kind.label("Type:").divider(divider);
            }
            div().flex().flex_col().pl(px(if self.1.is_some() { 30. } else { 70. })).gap(px(m::SPACING)).child(name).child(kind)
        }
    }

    #[test]
    fn editable_and_menu_values_begin_on_the_same_device_pixel() {
        let _lint = lint::Lint::new();
        let w = open_window(WindowOptions::new("Save", 320., 144.), |cx| Save(cx.new_view(|_| TextField::new().with_text("screenshot2")), None));
        // In Edit Host the row starts 30 points in. At 1.75× the
        // divider and the text inset can each cost a pixel.
        for divider in [None, Some(92.), Some(93.)] {
            w.update(move |form, cx| {
                form.1 = divider;
                cx.invalidate();
            });
            for s in [1., 1.25, 1.5, 1.75, 2.] {
                lint::drawn(&w, move |cx| cx.set_headless_scale(s));
                lint::until_drawn(&w, "the scaled fields", move |_, cx| cx.scale_factor() == s);
                let ink = lint::drawn(&w, review::drawn_text);
                let start = |name: &str| (ink.iter().find(|t| t.label == name).unwrap().left * s).round();
                assert_eq!(start("screenshot2"), start("PNG image"), "{s}× at {divider:?}");
            }
        }
        w.close();
    }
}

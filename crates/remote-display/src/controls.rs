//! Keep the password field, certificate decision and desktop controls in
//! the same native view as the connection they operate on.

use olo_kit::{
    Child, Cx, Element, FontWeight, Menu, ParentElement as _, Styled as _, WindowCx, canvas, div, icons, metrics as m, px, style, tr, undo,
    widgets::{Button, StringView, TextControl, TextField, button_row, divider_for, heading, inline_error, turning_of},
    words,
};

use super::{Input, RemoteDisplay, RemoteSurface, State};

impl RemoteDisplay {
    pub(super) fn editing(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        if !matches!(self.state, State::Form(_)) {
            return None;
        }
        [&self.computer, &self.username, &self.password].into_iter().find(|field| field.is_focused(cx))
    }

    /// The host can put this menu beside File and pass its commands to
    /// the view. The password never leaves its field through Cut or Copy.
    pub fn edit_menu(&self, cx: &WindowCx) -> Option<Menu> {
        let f = self.editing(cx)?.read(cx);
        let active = !f.is_composing();
        let copy = active && !f.is_password() && !f.selection().is_empty();
        Some(
            undo::edit_items_named(Menu::new("Edit"), (active && f.can_undo()).then_some(""), (active && f.can_redo()).then_some(""))
                .separator()
                .item("Cut", "cut")
                .key("x")
                .enabled(copy)
                .item("Copy", "copy")
                .key("c")
                .enabled(copy)
                .item("Paste", "paste")
                .key("v")
                .enabled(active)
                .separator()
                .item("Select All", "select-all")
                .key("a")
                .enabled(active && !f.text().is_empty()),
        )
    }

    pub(super) fn controls(&self, cx: &Cx<Self>) -> Element {
        let width = f32::from(self.available.width);
        let height = f32::from(self.available.height);
        let small = height < 260.;
        let mut column = div().w_full().max_w(px(460.)).flex().flex_col().gap(px(if small { m::TIGHT } else { m::SPACING }));
        let cancel = || Button::new("Cancel").on_click(cx.listener(|v, _, cx| v.disconnect(None, cx)));
        match &self.state {
            State::Form(problem) => {
                if height >= if problem.is_some() { 330. } else { 298. } {
                    let icon = canvas(|g, bounds| {
                        icons::paint(g, bounds, "remote-desktop");
                    })
                    .paint_key(0)
                    .size(px(48.))
                    .flex_shrink_0();
                    let title = div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(m::TIGHT))
                        .mb(px(m::TIGHT))
                        .child(div().flex().justify_center().child(icon))
                        .child(StringView::new("Remote Desktop").bold(true).size(style::TITLE_SIZE).height(style::line_row(style::TITLE_SIZE)).centred(true).cut(true))
                        .child(StringView::new("Use the account and Remote Desktop password on the other computer.").lines(3).centred(true).dim(true));
                    column = column.child(title);
                }
                let divider = divider_for(&["Computer:", "Username:", "Password:"]);
                column = column
                    .child(TextControl::new(cx, &self.computer).label("Computer:").divider(divider))
                    .child(TextControl::new(cx, &self.username).label("Username:").divider(divider))
                    .child(TextControl::new(cx, &self.password).label("Password:").divider(divider));
                let mut buttons = button_row();
                if let Some(problem) = problem {
                    let why = words::of_text(problem);
                    if small {
                        buttons = buttons.child(div().flex_1().min_w_0().child(StringView::new(why).cut_words(true).color(style::c(olo_kit::theme::palette().failure))));
                    } else {
                        column = column.child(inline_error(why));
                    }
                }
                column.child(buttons.child(Button::new("Connect").default(true).enabled(self.ready(cx)).on_click(cx.listener(|v, _, cx| v.connect(cx)))))
            }
            State::Connecting | State::SigningIn => {
                let status =
                    if matches!(self.state, State::Connecting) { tr!("Connecting to {}…", self.computer.read(cx).text()) } else { tr!("Signing in as {}…", self.username.read(cx).text()) };
                column.child(div().flex().items_center().gap(px(m::SPACING)).child(turning_of(m::LABEL_ROW)).child(div().flex_1().min_w_0().child(StringView::new(status).cut(true))).child(cancel()))
            }
            State::Certificate(fingerprint, _) => {
                let attempt = self.attempt;
                let address = self.computer.read(cx).text().to_owned();
                let guidance = StringView::new("Compare this SHA-256 fingerprint with the one on the remote computer before signing in.").small(small);
                let room = width.min(460.);
                let full_row = f32::from(style::text_width(fingerprint[..47].to_owned(), style::MONO_SIZE, style::mono_font(FontWeight::NORMAL)));
                let compact = room < full_row;
                let row_width = if compact { full_row * style::SMALL_SIZE / style::MONO_SIZE } else { full_row };
                let count = if room >= row_width { 16 } else { 8 };
                let lines = guidance.lines_at(room);
                let needed = (1 + 32 / count) as f32 * m::LABEL_ROW
                    + lines as f32 * style::LINE_HEIGHT * (if small { style::SMALL_SIZE } else { style::PLAIN_SIZE })
                    + 3. * (if small { m::TIGHT } else { m::SPACING })
                    + m::CONTROL_HEIGHT;
                let approve = Button::new("Connect Once").on_click(cx.listener(move |v, _, cx| v.approve(attempt, cx)));
                if room < approve.natural_width() + cancel().natural_width() + m::SPACING + 2. || room < row_width / 2. || height < needed.ceil() {
                    return column.child(StringView::new("Make the window larger to review this request.").wrap(true)).child(button_row().child(cancel()));
                }
                if height >= needed + m::LABEL_ROW + m::SPACING {
                    column = column.child(heading("Verify the certificate"));
                }
                column = column.child(StringView::new(address).bold(true).cut(true).height(m::LABEL_ROW)).child(guidance.lines(lines));
                let mut rows = div().flex().flex_col();
                // Only break between complete bytes of the SHA-256 fingerprint.
                for row in fingerprint.as_bytes().chunks(count * 3) {
                    let line = std::str::from_utf8(row).unwrap().trim_end_matches(':');
                    rows = rows.child(StringView::new(line.to_owned()).mono(true).small(compact).height(m::LABEL_ROW));
                }
                column.child(rows).child(button_row().child(cancel().default(true)).child(approve))
            }
            State::Desktop(surface, w, h) => self.desktop(surface, *w, *h, width, cx),
        }
    }

    fn desktop(&self, surface: &Child<RemoteSurface>, w: u16, h: u16, width: f32, cx: &Cx<Self>) -> Element {
        let mut bar = div().w_full().flex().items_center().gap(px(m::SPACING)).flex_shrink_0();
        if width >= 510. {
            let address = self.computer.read(cx).text().to_owned();
            bar = bar.child(div().flex_1().min_w_0().child(StringView::new(address).cut(true)));
        } else {
            bar = bar.justify_end();
        }
        if width >= 610. {
            bar = bar.child(StringView::new(format!("{w} × {h}")).dim(true));
        }
        let keys = Button::new("Ctrl+Alt+Delete").on_click(cx.listener(|v, _, cx| {
            for (key, pressed) in [(29, true), (56, true), (111, true), (111, false), (56, false), (29, false)] {
                v.send(Input::Key { key, pressed }, cx);
            }
            if let State::Desktop(surface, ..) = &v.state {
                surface.update(cx, RemoteSurface::focus);
            }
        }));
        let disconnect = Button::new("Disconnect").on_click(cx.listener(|v, _, cx| v.disconnect(None, cx)));
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .gap(px(m::TIGHT))
            .child(div().flex().flex_col().flex_1().min_h_0().overflow_hidden().child(surface.element()))
            .child(bar.child(keys).child(disconnect))
    }
}

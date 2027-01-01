//! Keep the password field, certificate decision and desktop controls in
//! the same native view as the connection they operate on.

use olo_kit::{
    Child, Cx, Element, FontWeight, Menu, ParentElement as _, Styled as _, WindowCx, canvas, div, icons, metrics as m, px, style, tr, undo,
    widgets::{Button, StringView, TextControl, TextField, button_row, divider_for, heading, inline_error, turning_of},
    words,
};

use super::{
    Input, Layout, RemoteDisplay, RemoteSurface, State,
    composition::{Session, SignIn},
};

/// Sizes and captions for the live sign-in form and its empty preview.
pub struct SignInLayout {
    pub divider: f32,
    pub fields: bool,
    pub gap: f32,
    pub connect: &'static str,
    pub button_width: f32,
    pub saved_width: Option<f32>,
    pub stacked: bool,
    width: f32,
    height: f32,
    minimum: f32,
}

impl SignInLayout {
    pub const WIDTH: f32 = 460.;
    pub const SHORT: f32 = 260.;
    pub const SAVED: &str = "Choose from Passwords…";
    pub const LABELS: [&str; 3] = ["Computer:", "Username:", "Password:"];
    pub const HINT: &str = "Host name or IP address";
    pub const TIPS: &str = "Use the account and Remote Desktop password on the other computer.";
    pub const ENLARGE: &str = "Make the window larger to see the computer and account.";

    pub fn new(width: f32, height: f32, view_only: bool) -> Self {
        let divider = divider_for(&Self::LABELS);
        let fields = width >= divider + m::BUTTON_MIN_WIDTH && height >= 2. * m::CONTROL_HEIGHT + 2. * m::TIGHT + 3. * m::LABEL_ROW;
        let gap = if height < Self::SHORT { m::TIGHT } else { m::SPACING };
        let connect = if view_only { "Connect to View" } else { "Connect" };
        let button_width = olo_kit::widgets::button_width(connect, false);
        let minimum = 4. * m::CONTROL_HEIGHT + 3. * gap + if height < Self::SHORT { 2. * m::TIGHT } else { m::TIGHT };
        Self { width, height, divider, fields, gap, connect, button_width, minimum, saved_width: None, stacked: false }
    }

    /// Keep typed sign-in available even in a tile too small for a
    /// second button. The native view and the sample use the same rows.
    pub fn with_saved_login(mut self, enabled: bool) -> Self {
        if enabled {
            let width = self.width.min(Self::WIDTH);
            let button = olo_kit::widgets::button_width(Self::SAVED, false);
            let stacked = width < self.button_width + m::SPACING + 2. + button + m::TIGHT;
            let row = if stacked { m::CONTROL_HEIGHT + self.gap } else { 0. };
            if width >= button + m::TIGHT && self.minimum + row <= self.height {
                self.saved_width = Some(button);
                self.stacked = stacked;
                self.minimum += row;
            }
        }
        self
    }

    pub fn password_fits(&self, extra: f32) -> bool {
        self.fields && self.height >= self.minimum + extra && self.width >= self.button_width + m::TIGHT
    }

    pub fn intro_fits(&self, extra: f32, problem: bool) -> bool {
        let row = if self.stacked { m::CONTROL_HEIGHT + self.gap } else { 0. };
        self.password_fits(extra) && self.height >= extra + row + if problem { 330. } else { 298. }
    }
}

impl RemoteDisplay {
    pub(super) fn editing(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        if self.layout.is_none() || !matches!(self.state, State::Form(_)) {
            return None;
        }
        [&self.computer, &self.username, &self.password].into_iter().find(|field| field.is_focused(cx) && field.read(cx).enabled())
    }

    /// Keep authentication fields in charge of Edit commands even
    /// when an OTalk app adds its own session controls.
    pub fn otalk_menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let file = Menu::new("File").app_items(None).item("New Window", "new-window").close_quit();
        let mut menus = vec![file];
        if let Some(edit) = self.edit_menu(cx) {
            menus.push(edit);
        }
        menus
    }

    /// The host can put this menu beside File and pass its commands to
    /// the view. The password never leaves its field through Cut or Copy.
    pub fn edit_menu(&self, cx: &WindowCx) -> Option<Menu> {
        if self.layout.is_none() || !matches!(self.state, State::Form(_)) {
            return None;
        }
        let field = self.editing(cx).map(|f| f.read(cx)).filter(|f| !f.is_composing());
        let copy = field.is_some_and(|f| !f.is_password() && !f.selection().is_empty());
        Some(
            undo::edit_items_named(Menu::new("Edit"), field.is_some_and(TextField::can_undo).then_some(""), field.is_some_and(TextField::can_redo).then_some(""))
                .separator()
                .item("Cut", "cut")
                .key("x")
                .enabled(copy)
                .item("Copy", "copy")
                .key("c")
                .enabled(copy)
                .item("Paste", "paste")
                .key("v")
                .enabled(field.is_some())
                .separator()
                .item("Select All", "select-all")
                .key("a")
                .enabled(field.is_some_and(|f| !f.text().is_empty())),
        )
    }

    pub(super) fn controls(&self, cx: &mut Cx<Self>) -> Element {
        let Some(layout) = self.layout.as_ref() else {
            return inline_error("Remote Desktop needs a complete sign-in form and session bar.");
        };
        let width = f32::from(self.available.width);
        let height = f32::from(self.available.height);
        let small = height < SignInLayout::SHORT;
        let mut column = div().w_full().max_w(px(SignInLayout::WIDTH)).flex().flex_col().gap(px(if small { m::TIGHT } else { m::SPACING }));
        let cancel = || Button::new("Cancel").on_click(cx.listener(|v, _, cx| v.disconnect(None, cx)));
        match &self.state {
            State::Form(problem) => {
                let form = SignInLayout::new(width, height, self.view_only);
                let SignInLayout { divider, fields, gap, connect: label, .. } = form;
                let field_width = width.min(SignInLayout::WIDTH) - divider - 2. * m::TEXT_INSET - 3.;
                let mut details = [None, None];
                let mut extra = 0.;
                // A long computer name can differ only at its end.
                // Reserve enough lines for each full name below its field.
                if fields {
                    for (field, detail) in [&self.computer, &self.username].into_iter().zip(&mut details) {
                        let text = field.read(cx).text();
                        if !text.is_empty() && f32::from(style::text_width(text.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))) > field_width {
                            let full = StringView::new(text.to_owned()).small(true);
                            let lines = full.lines_at(field_width);
                            extra += gap + (lines as f32 * style::LINE_HEIGHT * style::SMALL_SIZE).ceil();
                            *detail = Some(full.lines(lines));
                        }
                    }
                }
                let mut form = form.with_saved_login(layout.offers_login());
                if form.stacked && !form.password_fits(extra) {
                    form = SignInLayout::new(width, height, self.view_only);
                }
                // In a short window the failure shares the Connect row.
                if problem.is_some() && !form.stacked && (small || height < form.minimum + extra + 3. * m::LABEL_ROW + gap) {
                    if height >= form.minimum + extra + m::CONTROL_HEIGHT + gap && form.saved_width.is_some() {
                        form.minimum += m::CONTROL_HEIGHT + gap;
                        form.stacked = true;
                    } else {
                        form.saved_width = None;
                    }
                }
                let minimum = form.minimum;
                let password = form.password_fits(extra);
                let enlarge = || StringView::new(SignInLayout::ENLARGE).lines(3);
                if width > 0. || height > 0. {
                    for (field, enabled) in [(&self.computer, fields), (&self.username, fields), (&self.password, password)] {
                        if field.read(cx).enabled() != enabled {
                            field.update(cx, |f, cx| {
                                if !enabled && f.is_password() {
                                    f.clear_secret(cx);
                                }
                                f.set_enabled(enabled, cx);
                            });
                        }
                    }
                }
                if !fields {
                    return column.child(enlarge());
                }
                let roomy = form.intro_fits(extra, problem.is_some());
                // Leave room for the default button's outline in a short tile.
                let mut buttons = if small { button_row().mt(px(m::TIGHT)) } else { button_row() };
                for field in &layout.login {
                    match field {
                        SignIn::Badge if roomy => {
                            let icon = canvas(|g, b| {
                                icons::paint(g, b, "remote-desktop");
                            })
                            .paint_key(0)
                            .size(px(48.))
                            .flex_shrink_0();
                            column = column.child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap(px(m::TIGHT))
                                    .child(div().flex().justify_center().child(icon))
                                    .child(StringView::new("Remote Desktop").bold(true).size(style::TITLE_SIZE).height(style::line_row(style::TITLE_SIZE)).centred(true).cut(true)),
                            );
                        }
                        SignIn::Guidance if roomy => {
                            column = column.child(StringView::new(SignInLayout::TIPS).lines(3).centred(true).dim(true));
                        }
                        SignIn::Computer | SignIn::Account => {
                            let (input, index) = if *field == SignIn::Computer { (&self.computer, 0) } else { (&self.username, 1) };
                            column = column.child(TextControl::new(cx, input).label(SignInLayout::LABELS[index]).divider(divider));
                            if password && let Some(detail) = details[index].take() {
                                column = column.child(div().w_full().pl(px(divider)).child(detail));
                            }
                        }
                        SignIn::Password => {
                            if !password {
                                return column.child(enlarge());
                            }
                            column = column.child(TextControl::new(cx, &self.password).label(SignInLayout::LABELS[2]).divider(divider));
                        }
                        SignIn::SavedLogin if form.saved_width.is_some() => {
                            let attempt = self.attempt;
                            let view_only = self.view_only;
                            let choose = Button::new(SignInLayout::SAVED).enabled(self.saved_ready(cx)).on_click(cx.listener(move |v, _, cx| {
                                if v.attempt == attempt && v.view_only == view_only {
                                    v.choose_login(cx);
                                }
                            }));
                            if form.stacked {
                                column = column.child(button_row().child(choose));
                            } else {
                                buttons = buttons.child(choose);
                            }
                        }
                        SignIn::Issue => {
                            if let Some(problem) = problem {
                                let why = words::of_text(problem);
                                if small || height < minimum + extra + 3. * m::LABEL_ROW + gap {
                                    buttons = buttons.child(div().flex_1().min_w_0().child(StringView::new(why).cut_words(true).color(style::c(olo_kit::theme::palette().failure))));
                                } else {
                                    column = column.child(inline_error(why));
                                }
                            }
                        }
                        SignIn::Connect => {
                            let attempt = self.attempt;
                            let view_only = self.view_only;
                            return column.child(buttons.child(Button::new(label).default(true).enabled(self.ready(cx)).on_click(cx.listener(move |v, _, cx| {
                                if v.attempt == attempt && v.view_only == view_only {
                                    v.connect(cx);
                                }
                            }))));
                        }
                        _ => {}
                    }
                }
                column
            }
            State::Connecting | State::SigningIn => {
                let (host, account) = self.identity(cx);
                let room = width.min(460.);
                let status_width = room - cancel().natural_width() - m::LABEL_ROW - 2. * m::SPACING;
                let line_height = style::LINE_HEIGHT * if small { style::SMALL_SIZE } else { style::PLAIN_SIZE };
                let mut needed = 0.;
                let status = if matches!(self.state, State::Connecting) {
                    tr!("Connecting to {}…", host)
                } else {
                    let address = StringView::new(host.to_owned()).bold(true).small(small);
                    let rows = address.lines_at(room);
                    needed = (line_height * rows as f32).ceil() + if small { m::TIGHT } else { m::SPACING };
                    column = column.child(address.lines(rows));
                    tr!("Signing in as {}…", account)
                };
                let status = StringView::new(status).small(small);
                let rows = status.lines_at(status_width);
                needed += (line_height * rows as f32).ceil().max(m::CONTROL_HEIGHT);
                if status_width < m::BUTTON_MIN_WIDTH || height < needed {
                    return div()
                        .w_full()
                        .max_w(px(460.))
                        .flex()
                        .flex_col()
                        .gap(px(m::TIGHT))
                        .child(StringView::new("Make the window larger to see the computer and account.").lines(3))
                        .child(button_row().child(cancel()));
                }
                column.child(div().flex().items_center().gap(px(m::SPACING)).child(turning_of(m::LABEL_ROW)).child(div().flex_1().min_w_0().child(status.lines(rows))).child(cancel()))
            }
            State::Certificate(challenge) => {
                let fingerprint = &challenge.fingerprint;
                let attempt = self.attempt;
                let address = StringView::new(self.identity(cx).0.to_owned()).bold(true).small(small);
                let guidance = StringView::new("Compare this SHA-256 fingerprint with the one on the remote computer before signing in.").small(small);
                let room = width.min(460.);
                let full_row = f32::from(style::text_width(fingerprint[..47].to_owned(), style::MONO_SIZE, style::mono_font(FontWeight::NORMAL)));
                let compact = room < full_row;
                let row_width = if compact { full_row * style::SMALL_SIZE / style::MONO_SIZE } else { full_row };
                let count = if room >= row_width { 16 } else { 8 };
                let lines = guidance.lines_at(room);
                // An abbreviated host can hide which computer is asking
                // for approval. Reserve room for every line of the address.
                let identity_lines = address.lines_at(room);
                let mut needed = (32 / count) as f32 * m::LABEL_ROW
                    + (lines + identity_lines) as f32 * style::LINE_HEIGHT * (if small { style::SMALL_SIZE } else { style::PLAIN_SIZE })
                    + 3. * (if small { m::TIGHT } else { m::SPACING })
                    + m::CONTROL_HEIGHT;
                let approve = Button::new(if self.view_only { "View Once" } else { "Connect Once" }).enabled(!challenge.busy()).on_click(cx.listener(move |v, _, cx| v.approve_once(attempt, cx)));
                let mut buttons = button_row().child(cancel().default(true));
                let minimum = approve.natural_width() + cancel().natural_width() + m::SPACING + 6.;
                let mut separate = None;
                if self.trust.enabled() {
                    let remember = Button::new("Always Allow…").enabled(!challenge.busy()).on_click(cx.listener(move |v, e: &olo_kit::ClickEvent, cx| {
                        if e.standard_click() {
                            v.confirm_trust(attempt, cx);
                        }
                    }));
                    if room >= minimum + m::SPACING + 2. + remember.natural_width() {
                        buttons = buttons.child(remember);
                    } else if room >= remember.natural_width() && height >= needed + m::CONTROL_HEIGHT + m::SPACING {
                        separate = Some(button_row().child(remember));
                        needed += m::CONTROL_HEIGHT + m::SPACING;
                    }
                }
                if room < minimum || room < row_width / 2. || height < needed.ceil() {
                    return column.child(StringView::new("Make the window larger to review this request.").wrap(true)).child(button_row().child(cancel()));
                }
                if height >= needed + m::LABEL_ROW + m::SPACING {
                    column = column.child(heading("Verify the certificate"));
                }
                column = column.child(address.lines(identity_lines)).child(guidance.lines(lines));
                let mut rows = div().flex().flex_col();
                // Only break between complete bytes of the SHA-256 fingerprint.
                for row in fingerprint.as_bytes().chunks(count * 3) {
                    let line = std::str::from_utf8(row).unwrap().trim_end_matches(':');
                    rows = rows.child(StringView::new(line.to_owned()).mono(true).small(compact).height(m::LABEL_ROW));
                }
                column.child(rows).children(separate).child(buttons.child(approve))
            }
            State::Desktop(surface, w, h) => self.desktop(layout, surface, (*w, *h), width, cx),
        }
    }

    fn desktop(&self, layout: &Layout, surface: &Child<RemoteSurface>, (w, h): (u16, u16), width: f32, cx: &Cx<Self>) -> Element {
        let attempt = self.attempt;
        let attention = || {
            Button::new("Ctrl+Alt+Delete").on_click(cx.listener(move |v, _, cx| {
                if v.view_only || v.attempt != attempt || !matches!(v.state, State::Desktop(..)) || !v.layout.as_ref().is_some_and(|l| l.bar.contains(&Session::Attention)) {
                    return;
                }
                for (key, pressed) in [(29, true), (56, true), (111, true), (111, false), (56, false), (29, false)] {
                    v.send(Input::Key { key, pressed }, cx);
                }
                if let State::Desktop(surface, ..) = &v.state {
                    surface.update(cx, RemoteSurface::focus);
                }
            }))
        };
        let disconnect = || {
            Button::new("Disconnect").on_click(cx.listener(move |v, _, cx| {
                if v.attempt == attempt && matches!(v.state, State::Desktop(..)) {
                    v.disconnect(None, cx);
                }
            }))
        };
        let show_keys = !self.view_only && layout.bar.contains(&Session::Attention);
        let buttons = disconnect().natural_width() + if show_keys { attention().natural_width() + m::SPACING } else { 0. };
        let compact = width < buttons + 210.;
        let mut bar = div().w_full().flex().items_center().gap(px(m::SPACING)).flex_shrink_0();
        let mut identity = None;
        for part in &layout.bar {
            match part {
                Session::Computer => {
                    let name = self.identity(cx).0.to_owned();
                    let label = StringView::new(name).name(true).bold(true);
                    if compact {
                        identity = Some(label);
                        bar = bar.justify_end();
                    } else {
                        bar = bar.child(div().flex_1().min_w_0().child(label));
                    }
                    if self.view_only {
                        bar = bar.child(StringView::new("View only").dim(true));
                    }
                }
                Session::Dimensions if width >= buttons + 370. => bar = bar.child(StringView::new(format!("{w} × {h}")).dim(true)),
                Session::Attention if show_keys => bar = bar.child(attention()),
                Session::Disconnect => bar = bar.child(disconnect()),
                _ => {}
            }
        }
        if let Some(identity) = identity {
            bar = div().w_full().flex().flex_col().gap(px(m::TIGHT)).flex_shrink_0().child(identity).child(bar);
        }
        let desktop = div().flex().flex_col().flex_1().min_h_0().overflow_hidden().child(surface.element());
        let content = div().size_full().flex().flex_col().min_h_0().gap(px(m::TIGHT));
        if layout.bar_first { content.child(bar).child(desktop) } else { content.child(desktop).child(bar) }
    }
}

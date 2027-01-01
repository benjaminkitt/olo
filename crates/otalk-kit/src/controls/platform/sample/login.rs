//! A picture of the empty form. The sample never owns fields, a password
//! buffer, or any way to start a connection.

use super::*;
use olo_kit::{
    TextAlign,
    para::{self, Para},
    widgets::{self, DISABLED_OPACITY},
};
use olo_remote_display::SignInLayout as Form;

#[derive(Hash)]
pub(super) struct Preview {
    badge: bool,
    tips: bool,
    tips_first: bool,
    view_only: bool,
    saved: bool,
}

impl Preview {
    pub(super) fn new(login: &Node, model: &Node) -> Self {
        // The login has at most two optional parts before the fixed fields.
        let mut intro = login.children.iter().take(2).filter(|c| visible(c)).map(|c| c.kind.as_str());
        let badge = intro.clone().any(|c| c == "RemoteBadge");
        let tips = intro.clone().any(|c| c == "RemoteGuidance");
        let tips_first = intro.next() == Some("RemoteGuidance");
        let view_only = model.children.iter().take(3).any(|c| visible(c) && c.kind == "RemoteScreen" && c.flag("view_only"));
        let saved = login.children.iter().take(8).any(|c| visible(c) && c.kind == "SavedLogin");
        Self { badge, tips, tips_first, view_only, saved }
    }

    pub(super) fn paint(&self, g: &mut Painter, b: Rect, p: &Palette) {
        let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
        if w < m::LABEL_ROW || h < para::line_height(style::PLAIN_SIZE) {
            return;
        }
        let width = w.min(Form::WIDTH);
        let column = slice(b, true, (w - width) / 2., width);
        let form = Form::new(width, h, self.view_only).with_saved_login(self.saved);
        let normal = || style::ui_font(FontWeight::NORMAL);
        let gap = form.gap;
        let password = form.password_fits(0.);
        let roomy = form.intro_fits(0., false);
        let badge = roomy && self.badge;
        let title = style::line_row(style::TITLE_SIZE);
        let intro = if badge { 48. + m::TIGHT + title + gap } else { 0. };
        let margin = if h < Form::SHORT { m::TIGHT } else { 0. };
        let fields = if password {
            4. * m::CONTROL_HEIGHT + 3. * gap + margin + if form.stacked { m::CONTROL_HEIGHT + gap } else { 0. }
        } else if form.fields {
            2. * (m::CONTROL_HEIGHT + gap)
        } else {
            0.
        };
        let note = if !password {
            Some(Form::ENLARGE)
        } else if roomy && self.tips {
            Some(Form::TIPS)
        } else {
            None
        };
        let note = note.map(|label| {
            let label = tr(label);
            let room = ((h - fields - intro) / para::line_height(style::PLAIN_SIZE)) as usize;
            let mut lines = Para::plain(label, style::PLAIN_SIZE, normal(), style::secondary_text(p), width, Some(room.clamp(1, 3)));
            lines.align = TextAlign::Center;
            lines.w = width;
            (label, lines)
        });
        let message = note.as_ref().map_or(0., |(_, lines)| lines.h + if password { gap } else { 0. });
        let mut y = (h - fields - intro - message).max(0.) / 2.;
        let note_y = if !password {
            y + fields
        } else if self.tips_first {
            y
        } else {
            y + intro
        };
        if let Some((label, lines)) = note {
            let area = slice(column, false, note_y, lines.h.min(h - note_y));
            lines.paint(g, area.origin);
            describe(g, area, "Label", label, None);
        }
        if !form.fields {
            return;
        }
        if badge {
            let top = y + if self.tips_first { message } else { 0. };
            let icon = slice(column, false, top, 48.);
            icons::paint(g, style::snap_centred(g, icon.center(), 48., 48.), "remote-desktop");
            let row = slice(column, false, top + 48. + m::TIGHT, title);
            let name = tr("Remote Desktop");
            style::label_fit(g, row.center().x, row.center().y, style::Align::Center, name, style::TITLE_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), row.size.width);
            describe(g, row, "Label", name, None);
        }
        y += intro + if password { message } else { 0. };
        for (index, label) in Form::LABELS.into_iter().take(if password { 3 } else { 2 }).enumerate() {
            let row = slice(column, false, y, m::CONTROL_HEIGHT);
            let frame = style::snap(g, slice(row, true, form.divider, width - form.divider));
            style::label(g, row.left(), frame.center().y, style::Align::Left, tr(label), style::PLAIN_SIZE, normal(), style::disabled_text(p));
            g.with_element_opacity(Some(DISABLED_OPACITY), |g| style::sunken(g, frame, p, false));
            if index == 0 {
                let inset = px(m::TEXT_INSET);
                style::label_whole(g, frame.left() + inset, frame.center().y, tr(Form::HINT), style::PLAIN_SIZE, normal(), style::disabled_text(p), frame.size.width - 2. * inset);
            }
            let role = if index == 2 { "PasswordInput" } else { "TextInput" };
            describe(g, frame, role, olo_kit::words::label_name(tr(label)), None);
            y += m::CONTROL_HEIGHT + gap;
        }
        if !password {
            return;
        }
        let mut button = |label: &'static str, right: f32, top: f32, size: f32| {
            let row = slice(column, false, top + margin, m::CONTROL_HEIGHT);
            let frame = style::snap(g, slice(row, true, right - size, size));
            let label = tr(label);
            // The example has no default action. A light button fades as a
            // whole, while a dark button paints its own disabled face.
            let fade = !p.is_dark();
            g.with_element_opacity(fade.then_some(DISABLED_OPACITY), |g| {
                widgets::button_face(g, frame, widgets::ControlState { enabled: fade, ..Default::default() });
                let ink = if fade { style::c(p.control_text) } else { style::disabled_text(p) };
                style::label(g, frame.center().x, frame.center().y, style::Align::Center, label, style::PLAIN_SIZE, normal(), ink);
            });
            describe(g, frame, "Button", label, None);
        };
        if let Some(size) = form.saved_width {
            if form.stacked {
                button(Form::SAVED, width, y, size);
                y += m::CONTROL_HEIGHT + gap;
            } else {
                button(Form::SAVED, width - form.button_width - m::SPACING - 2., y, size);
            }
        }
        button(form.connect, width, y, form.button_width);
    }
}

//! A mode can outlast a notice. Give it room in the existing chrome so
//! entering a mode leaves the terminal's rows and columns alone.
use super::*;
use olo_kit::{SharedString, relative};

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Modes {
    key: Option<SharedString>,
    copy: Option<SharedString>,
}

impl Modes {
    pub(super) fn new(copy: Option<String>) -> Self {
        let key = app().keymap.active_mode_name().map(|name| format!("MODE: {}", name.to_uppercase()).into());
        Self { key, copy: copy.map(SharedString::from) }
    }

    pub(super) fn active(&self) -> bool {
        self.key.is_some() || self.copy.is_some()
    }

    pub(super) fn row(self) -> Option<Element> {
        if !self.active() {
            return None;
        }
        // A long copy search must leave room for an independent key mode.
        let both = self.key.is_some() && self.copy.is_some();
        let labels = self.key.into_iter().chain(self.copy).map(|name| {
            let label = badge(name);
            if both { label.max_w(relative(0.65)) } else { label }
        });
        Some(div().flex().flex_row().items_center().min_w_0().gap(px(m::TIGHT)).children(labels))
    }
}

fn badge(name: SharedString) -> Element {
    let font = style::ui_font(FontWeight::BOLD);
    let width = style::text_width(name.clone(), style::SMALL_SIZE, font.clone()).ceil() + px(2. * m::TIGHT);
    let key = style::key(("rex-mode", &name));
    canvas(move |g, b| {
        let p = theme::palette();
        style::fill_rect(g, b, style::c(p.tab_focused));
        style::raised(g, b, &p);
        let room = b.size.width - px(2. * m::TIGHT);
        style::label_fit_middle(g, b.center().x, b.center().y, style::Align::Center, name.clone(), style::SMALL_SIZE, font.clone(), style::c(p.tab_text_focused), room);
        g.agent(agent::Node { role: "Status", name: Some(name.clone()), bounds: b, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .w(width)
    .min_w_0()
    .h(px(STATUS_ROW_H))
}

/// Keep some of the location or title visible even during a long copy search.
pub(super) fn beside(line: Element, modes: Option<Element>) -> Element {
    let Some(labels) = modes else { return line };
    div().w_full().min_w_0().flex().flex_row().items_center().gap(px(m::TIGHT)).child(labels.max_w(relative(0.6))).child(div().flex_1().min_w_0().child(line))
}

/// Focus layouts can hide every bar. Stay inside the pane area in that case.
pub(super) fn inset(labels: Element, minimized: bool) -> Element {
    let bottom = m::SPACING + if minimized { crate::settings::PANE_HEADER + m::SPACING } else { 0. };
    div().absolute().bottom(px(bottom)).left(px(m::SPACING)).max_w(relative(0.6)).child(labels)
}

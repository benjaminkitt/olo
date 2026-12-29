//! Native Olo overlays inside Rex workspace windows:
//! - Command Palette (`⇧⌘P`)
//! - Go to Anything (`⌘P`)
//! - `rex.ui` Custom Prompts (`input` & `pick` with `multiple`, `allow_other`, 16 Rex icons)
//! - Which-Key Sequence Hints HUD (`KeyHint`)
//! - Quick Look (`⌘Y`) image & text preview
//! - Auto-Approve 30 s Countdown Pill & Password Prompt Autofill Banner

use std::collections::HashSet;

use olo_kit::{
    Child, CursorStyle, Element, FontWeight, InteractiveElement as _, MouseButton, ParentElement as _, SharedString, Styled as _, WindowCx, agent, canvas, div, icons, metrics as m, point, px, style,
    theme,
    widgets::{Button, KeyHint, StringView, TextControl, TextField},
};
use olo_rex_client::ClientPromptRequested;

use crate::{hub::BlockKey, keymap::SequenceHint};

pub struct ActiveOverlay {
    pub call: crate::hub::client::Call,
    pub target: crate::ui::Destination,
    pub req: ClientPromptRequested,
    query: String,
    pub field: Child<TextField>,
    pub size: Option<olo_kit::Size<olo_kit::Pixels>>,
    // The prompt's order is fixed. Cache only the matching row positions
    // and keep selections by server ID, including rows hidden by a filter.
    filtered: Vec<usize>,
    selected_idx: Option<usize>,
    first: usize,
    wheel_pixels: f32,
    checked_ids: HashSet<String>,
}

pub enum PromptReply {
    Text(String),
    Ids(Vec<String>),
    Cancelled,
}

impl PromptReply {
    pub fn result(self) -> serde_json::Value {
        match self {
            Self::Text(text) => serde_json::json!({ "text": text }),
            Self::Ids(ids) => serde_json::json!({ "ids": ids }),
            Self::Cancelled => serde_json::json!({ "cancelled": true }),
        }
    }
}

impl ActiveOverlay {
    pub fn new<V: olo_kit::View>(call: crate::hub::client::Call, target: crate::ui::Destination, req: ClientPromptRequested, cx: &mut olo_kit::Cx<V>) -> Option<Self> {
        let spec = &req.prompt;
        let items = spec.items.as_deref().unwrap_or_default();
        let mut ids = HashSet::new();
        if !matches!(spec.kind.as_str(), "input" | "pick") || spec.kind == "pick" && (spec.multiple && spec.allow_other || items.iter().any(|it| it.id.is_empty() || !ids.insert(&it.id))) {
            call.unsupported("This client cannot show the requested prompt");
            return None;
        }
        let query = spec.value.clone().unwrap_or_default();
        let checked_ids = items.iter().filter(|it| it.selected).map(|it| it.id.clone()).collect();
        // Undo history and a pending paste belong to this prompt alone.
        let field = olo_kit::widgets::text_field(cx, |f| f.name(spec.title.clone()).hint(spec.placeholder.clone().unwrap_or_default()).keeps_enter().with_text(query.clone()));
        let mut picker = Self { call, target, req, query, field, size: None, filtered: Vec::new(), selected_idx: None, first: 0, wheel_pixels: 0., checked_ids };
        picker.rebuild(true);
        Some(picker)
    }

    fn rebuild(&mut self, initial: bool) {
        self.first = 0;
        self.wheel_pixels = 0.;
        if self.req.prompt.kind != "pick" {
            return;
        }
        self.filtered.clear();
        for (index, item) in self.req.prompt.items.iter().flatten().enumerate() {
            let labels = [Some(item.title.as_str()), item.subtitle.as_deref(), item.detail.as_deref()];
            if self.query.is_empty() || labels.into_iter().flatten().any(|label| fuzzy_score(label, &self.query).is_some()) {
                self.filtered.push(index);
            }
        }
        self.selected_idx = self.suggested(initial);
    }

    fn matches(&self) -> impl Iterator<Item = &olo_rex_client::PromptItem> {
        let items = self.req.prompt.items.as_deref().unwrap_or_default();
        self.filtered.iter().map(move |&index| &items[index])
    }

    // A filter can suggest rows without choosing one. When text is an
    // answer, only a unique title or an explicit selection identifies a row.
    fn suggested(&self, initial: bool) -> Option<usize> {
        if self.filtered.is_empty() {
            return None;
        }
        let free = self.req.prompt.allow_other && !self.query.is_empty();
        if initial && let Some(i) = self.matches().position(|it| it.selected && (!free || it.title == self.query)) {
            return Some(i);
        }
        if !free {
            return Some(0);
        }
        let mut exact = self.matches().enumerate().filter(|(_, it)| it.title == self.query);
        let (i, _) = exact.next()?;
        exact.next().is_none().then_some(i)
    }

    fn selected(&self) -> Option<&olo_rex_client::PromptItem> {
        self.matches().nth(self.selected_idx?)
    }

    pub fn filter(&mut self, text: String) {
        if text != self.query {
            self.query = text;
            self.rebuild(false);
        }
    }

    pub fn step(&mut self, forward: bool) {
        self.advance(forward, 1);
    }

    fn advance(&mut self, forward: bool, amount: usize) {
        let Some(last) = self.filtered.len().checked_sub(1) else { return };
        let index = match (self.selected_idx, forward) {
            (Some(i), true) => i.saturating_add(amount),
            (Some(i), false) => i.saturating_sub(amount),
            (None, true) => self.first,
            (None, false) if self.first != 0 => self.first,
            (None, false) => last,
        };
        self.selected_idx = Some(index.min(last));
        self.wheel_pixels = 0.;
    }

    fn layout(&self, height: f32) -> Layout {
        Layout::new(self.size.map_or(height, |s| f32::from(s.height)), self.req.action.is_some())
    }

    fn start(&self, rows: usize) -> usize {
        let first = self.first.min(self.filtered.len().saturating_sub(rows));
        self.selected_idx.map_or(first, |index| first.min(index).max(index.saturating_sub(rows - 1)))
    }

    pub fn page(&mut self, forward: bool, height: f32) {
        let rows = self.layout(height).rows;
        let top = self.start(rows);
        self.advance(forward, rows);
        self.first = if forward { top.saturating_add(rows) } else { top.saturating_sub(rows) };
    }

    pub fn wheel(&mut self, event: &olo_kit::ScrollWheelEvent, height: f32) -> bool {
        let rows = self.layout(height).rows;
        if self.filtered.len() <= rows {
            return false;
        }
        let stride = ROW + GAP;
        self.wheel_pixels -= f32::from(event.delta.pixel_delta(px(stride)).y);
        let delta = (self.wheel_pixels / stride) as isize;
        self.wheel_pixels %= stride;
        let first = self.start(rows);
        let next = first.saturating_add_signed(delta).min(self.filtered.len() - rows);
        if next == first {
            return false;
        }
        self.first = next;
        // Browsing must never choose an item. Return cannot submit a row
        // that moved out of view. Checked items survive scrolling.
        if self.selected_idx.is_some_and(|i| !(next..next + rows).contains(&i)) {
            self.selected_idx = None;
        }
        true
    }

    pub fn toggle(&mut self, id: Option<&str>) {
        if !self.req.prompt.multiple {
            return;
        }
        let found = match id {
            Some(id) => self.matches().find(|it| it.id == id),
            None => self.selected(),
        };
        if let Some(id) = found.map(|it| it.id.clone())
            && !self.checked_ids.remove(&id)
        {
            self.checked_ids.insert(id);
        }
    }

    pub fn answer(&self, clicked: Option<&str>) -> Option<PromptReply> {
        let prompt = &self.req.prompt;
        if prompt.kind == "input" {
            return clicked.is_none().then(|| PromptReply::Text(self.query.clone()));
        }
        if prompt.multiple {
            // The user's choices survive filtering. Return them in server order.
            let ids = prompt.items.iter().flatten().filter(|it| self.checked_ids.contains(&it.id)).map(|it| it.id.clone()).collect();
            return Some(PromptReply::Ids(ids));
        }
        let found = match clicked {
            Some(id) => self.matches().find(|it| it.id == id),
            None => self.selected(),
        };
        if let Some(item) = found {
            return Some(PromptReply::Ids(vec![item.id.clone()]));
        }
        (clicked.is_none() && prompt.allow_other && !self.query.is_empty()).then(|| PromptReply::Text(self.query.clone()))
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum JumpTarget {
    Pane(BlockKey),
    Window { host_key: String, session_id: String, window_id: String },
    Session { host_key: String, session_id: String },
    Host(String),
    Directory(String),
}

/// Map Rex's 16 official `rex.ui` prompt icon names to Olo SVG icon names.
pub fn map_rex_icon(name: Option<&str>) -> &'static str {
    match name.unwrap_or_default() {
        "terminal" | "shell" => "terminal",
        "folder" | "directory" => "folder",
        "file" | "document" => "document",
        "git" | "branch" | "repo" => "git",
        "server" | "host" | "computer" => "network",
        "globe" | "web" | "link" => "network",
        "key" | "lock" | "secret" => "passwords",
        "gear" | "settings" | "wrench" => "preferences",
        "search" | "find" => "search",
        "bolt" | "zap" | "activity" => "activity",
        "warning" | "alert" | "error" => "warning",
        "check" | "done" => "check",
        "plus" | "add" => "plus",
        "trash" | "delete" => "trash",
        "star" | "bookmark" => "star",
        _ => "rex",
    }
}

/// Simple crisp fuzzy matcher scoring matches by word boundary and substring proximity.
pub fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    let q = needle.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let h = haystack.to_ascii_lowercase();
    if h == q {
        return Some(1000);
    }
    if h.starts_with(&q) {
        return Some(800 - h.len() as i32);
    }
    if let Some(idx) = h.find(&q) {
        return Some(600 - idx as i32 * 2);
    }
    let mut score = 0i32;
    let mut hi = h.chars();
    for nc in q.chars() {
        let mut found = false;
        let mut skipped = 0;
        for hc in hi.by_ref() {
            if hc == nc {
                found = true;
                score += 20 - skipped.min(18);
                break;
            }
            skipped += 1;
        }
        if !found {
            return None;
        }
    }
    Some(score)
}

/// The backdrop shared by prompts and key hints.
pub fn overlay_card_back(label: &'static str) -> Element {
    canvas(move |g, b| {
        let p = theme::palette();
        style::fill_rect(g, b, style::c(p.panel_background));
        style::raised(g, b, &p);
        g.agent(agent::Node { role: "Dialog", name: Some(label.into()), bounds: b, enabled: true, ..Default::default() });
    })
    .paint_key(style::key(label))
    .absolute()
    .inset_0()
}

const ROW: f32 = m::CONTROL_HEIGHT + 2.0;
const GAP: f32 = 2.0;
const CARD: f32 = 520.0;

struct Layout {
    top: f32,
    inset: f32,
    gap: f32,
    label: f32,
    rows: usize,
}

impl Layout {
    fn new(height: f32, action: bool) -> Self {
        let labels = if action { 2.0 } else { 1.0 };
        let compact = height < 300.0;
        let (top, inset, gap, label) = if compact { (m::TIGHT, m::CARD_INSET, m::TIGHT, m::LABEL_ROW) } else { (56.0, m::WINDOW_INSET, m::SPACING, m::CONTROL_HEIGHT) };
        let fixed = top + 2.0 * inset + labels * label + 2.0 * m::CONTROL_HEIGHT + (2.0 + labels) * gap + m::TIGHT;
        let rows = (((height - fixed - gap + GAP) / (ROW + GAP)) as usize).clamp(1, 10);
        Self { top, inset, gap, label, rows }
    }
}

// The two optional labels share half the space after their gutters.
fn annotation_width(width: f32, count: u8) -> f32 {
    if count == 0 {
        return 0.0;
    }
    let count = f32::from(count);
    ((width - count * m::SPACING) / (2.0 * count)).floor().max(0.0)
}

pub fn render_active_overlay(
    cx: &WindowCx,
    overlay: &ActiveOverlay,
    on_dismiss: impl Fn(&(), &mut WindowCx) + 'static,
    on_pick: impl Fn(&String, &mut WindowCx) + 'static,
    on_confirm: impl Fn(&(), &mut WindowCx) + 'static,
) -> Element {
    let on_dismiss = std::rc::Rc::new(on_dismiss);
    let choose = std::rc::Rc::new(on_pick);
    let on_confirm = std::rc::Rc::new(on_confirm);

    let dismiss_bg = on_dismiss.clone();
    let scrim = div()
        .absolute()
        .inset_0()
        .child(
            canvas(|g, b| {
                g.paint_quad(olo_kit::fill(b, style::c([0, 0, 0, 96])));
            })
            .paint_key(1)
            .size_full(),
        )
        .on_mouse_down(MouseButton::Left, move |_, cx| {
            dismiss_bg(&(), cx);
            cx.stop_propagation();
        });

    let prompt = &overlay.req.prompt;
    let confirm = prompt.confirm.as_deref().unwrap_or("Confirm").to_owned();
    let size = overlay.size.unwrap_or_else(|| cx.viewport_size());
    let layout = overlay.layout(f32::from(size.height));
    let width = (f32::from(size.width) - 2.0 * m::WINDOW_INSET).min(CARD) - 2.0 * layout.inset;
    let confirm_width = (width - olo_kit::widgets::button_width("Cancel", false) - m::SPACING).max(m::BUTTON_MIN_WIDTH);
    let mut body = div().flex().flex_col().gap(px(layout.gap)).w_full();
    if let Some(action) = &overlay.req.action {
        body = body.child(StringView::new(action.clone()).height(layout.label).size(style::SMALL_SIZE).cut(true));
    }
    let title = StringView::new(prompt.title.clone()).height(layout.label).bold(true).cut(true);
    if prompt.kind == "pick" && prompt.multiple {
        body = body.child(
            div()
                .w_full()
                .flex()
                .gap(px(m::SPACING))
                .child(div().flex_1().min_w_0().child(title))
                .child(StringView::new(olo_kit::tr!("{} selected", overlay.checked_ids.len())).height(layout.label).dim(true)),
        );
    } else {
        body = body.child(title);
    }
    body = body.child(TextControl::new(cx, &overlay.field));
    if prompt.kind == "pick" {
        let mut list = div().flex().flex_col().gap(px(GAP)).w_full();
        let start = overlay.start(layout.rows);
        if overlay.filtered.is_empty() {
            let message = if overlay.query.is_empty() { "No choices available." } else { "No matching choices." };
            list = list.child(StringView::new(message).height(ROW).dim(true).cut(true));
        }
        for (rank, it) in overlay.matches().enumerate().skip(start).take(layout.rows) {
            let selected = Some(rank) == overlay.selected_idx;
            let checked = prompt.multiple.then(|| overlay.checked_ids.contains(&it.id));
            let id = it.id.clone();
            let choose = choose.clone();
            list = list.child(prompt_item_row(it, selected, checked, move |cx| choose(&id, cx)));
        }
        body = body.child(list);
    }
    let enabled = prompt.kind != "pick" || prompt.multiple || overlay.selected().is_some() || prompt.allow_other && !overlay.query.is_empty();
    body = body.child(
        div()
            .flex()
            .flex_row()
            .justify_end()
            .gap(px(m::SPACING))
            .pt(px(m::TIGHT))
            .child(Button::new("Cancel").on_click(move |_, cx| on_dismiss(&(), cx)))
            .child(Button::new(confirm).max_width(confirm_width).enabled(enabled).default(true).on_click(move |_, cx| on_confirm(&(), cx))),
    );
    let card = div().relative().w(px(CARD)).max_w_full().p(px(layout.inset)).on_mouse_down(MouseButton::Left, |_, cx| cx.stop_propagation()).child(overlay_card_back("Rex Prompt")).child(body);

    div().absolute().inset_0().child(scrim).child(div().absolute().inset_0().flex().flex_col().items_center().pt(px(layout.top)).px(px(m::WINDOW_INSET)).child(card))
}

fn prompt_item_row(item: &olo_rex_client::PromptItem, selected: bool, checked: Option<bool>, on_click: impl Fn(&mut WindowCx) + 'static) -> Element {
    let icon_name = map_rex_icon(item.icon.as_deref());
    let key = style::key((&item.id, &item.title, &item.subtitle, &item.detail, icon_name, selected, checked));
    let id = SharedString::from(item.id.clone());
    let name = SharedString::from(item.title.clone());
    let t_paint = match checked {
        Some(true) => format!("☑ {name}"),
        Some(false) => format!("☐ {name}"),
        None => item.title.clone(),
    };
    let s_paint = item.subtitle.clone().unwrap_or_default();
    let d_paint = item.detail.clone();
    canvas(move |g, b| {
        let p = theme::palette();
        g.agent(agent::Node { role: "Row", name: Some(name.clone()), value: Some(id.clone()), bounds: b, enabled: true, clickable: true, checked, selected: Some(selected), ..Default::default() });
        if selected {
            style::fill_rect(g, b, style::c(p.list_selected_background));
        }
        let ink = style::c(if selected { p.list_selected_item_text } else { p.panel_text });
        let quiet = if selected { ink.opacity(0.8) } else { style::secondary_text(&p) };
        let icon_r = style::snap_centred(g, point(b.left() + px(16.0), b.center().y), 16.0, 16.0);
        if !icons::paint(g, icon_r, icon_name) {
            icons::paint(g, icon_r, "terminal");
        }
        let left = b.left() + px(30.0);
        let mut right = b.right() - px(m::SPACING);
        let detail = d_paint.as_ref().filter(|s| !s.is_empty());
        let subtitle = (!s_paint.is_empty()).then_some(&s_paint);
        let width = px(annotation_width(f32::from(right - left), u8::from(subtitle.is_some()) + u8::from(detail.is_some())));
        for text in [detail, subtitle].into_iter().flatten() {
            let bounds = style::label_fit(g, right, b.center().y, style::Align::Right, text.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), quiet, width);
            right = bounds.left() - px(m::SPACING);
        }
        style::label_fit(
            g,
            left,
            b.center().y,
            style::Align::Left,
            t_paint.clone(),
            style::PLAIN_SIZE,
            style::ui_font(if selected { FontWeight::BOLD } else { FontWeight::NORMAL }),
            ink,
            (right - left).max(px(0.0)),
        );
    })
    .paint_key(key)
    .w_full()
    .h(px(ROW))
    .cursor(CursorStyle::PointingHand)
    .on_mouse_down(MouseButton::Left, move |_, cx| {
        on_click(cx);
        cx.stop_propagation();
    })
}

// KeyHint sizes the cap and translated label together. Use that exact
// width so the toast can reserve Escape without wrapping a second line.
fn hint_width(item: &mut Element) -> olo_kit::Pixels {
    use olo_kit::{AbsoluteLength, DefiniteLength, Length};
    match item.style().size.width {
        Some(Length::Definite(DefiniteLength::Absolute(AbsoluteLength::Pixels(width)))) => width,
        _ => px(f32::INFINITY),
    }
}

pub fn render_which_key_hud(prefix: &str, hints: &[SequenceHint], show: Option<(olo_kit::Pixels, Element)>) -> Element {
    let mut row = div().flex().flex_row().items_center().gap(px(m::SECTION));
    if show.is_none() {
        row = row.flex_wrap();
    }
    let mut cancel = olo_kit::IntoElement::into_element(KeyHint::new("Esc", "Cancel"));
    let mut remaining = show.as_ref().map(|(width, _)| *width - px(4. * m::WINDOW_INSET) - hint_width(&mut cancel));
    for h in hints.iter().take(10) {
        let lbl = if h.is_prefix { format!("+{}", h.label) } else { h.label.clone() };
        let mut item = olo_kit::IntoElement::into_element(KeyHint::new(h.next_key.clone(), lbl));
        if let Some(room) = &mut remaining {
            let needed = hint_width(&mut item) + px(m::SECTION);
            if needed > *room {
                break;
            }
            *room -= needed;
        }
        row = row.child(item);
    }
    row = row.child(cancel);
    let heading = StringView::new(format!("Sequence: {prefix} …")).bold(true);
    let heading = if show.is_some() {
        div().flex().items_center().gap(px(m::SECTION)).child(heading.cut(true)).child(StringView::new("Show Keys").dim(true).unlabelled())
    } else {
        olo_kit::IntoElement::into_element(heading)
    };

    div().absolute().bottom(px(m::WINDOW_INSET)).left(px(m::WINDOW_INSET)).right(px(m::WINDOW_INSET)).flex().justify_center().child(
        div()
            .relative()
            .px(px(m::WINDOW_INSET))
            .py(px(m::SPACING))
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .child(overlay_card_back("Sequence Hints"))
            .child(heading)
            .child(row)
            .children(show.map(|(_, button)| button)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_pickers_leave_the_footer_and_the_title_room() {
        for height in [180.0, 220.0, 234.0, 300.0, 388.0, 800.0] {
            for action in [false, true] {
                let layout = Layout::new(height, action);
                let labels = if action { 2.0 } else { 1.0 };
                let controls = labels * layout.label + 2.0 * m::CONTROL_HEIGHT + (labels + 2.0) * layout.gap + m::TIGHT;
                let rows = layout.rows as f32 * (ROW + GAP) - GAP;
                assert!(layout.top + 2.0 * layout.inset + controls + rows <= height);
            }
        }
        for width in [164.0, 264.5, 476.0] {
            for n in [1u8, 2] {
                let left = width - f32::from(n) * (annotation_width(width, n) + m::SPACING);
                assert!(left >= (width - f32::from(n) * m::SPACING) / 2.0);
            }
        }
    }
}

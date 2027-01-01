//! Draw a focused pane with the proposed controls and a fixed example.
//! The drawing has no terminal, clipboard callbacks or pane reference.

use super::*;
use olo_kit::widgets::{GLYPH_BUTTON, Glyph};

pub(super) fn workspace(n: &Node) -> Piece {
    let direct = |kind: &str| n.children.iter().take(32).find(|child| child.kind == kind && visible(child));
    let header = direct("WorkspaceArea")
        .filter(|area| area.children.len() <= 32 && area.children.iter().all(visible))
        .and_then(|area| crate::controls::workspace::area(area).ok())
        .map(|area| area.pane_header());
    let body = Piece::Art(Scene::Console(header));
    let Some(nav) = direct("Navigator") else { return body };
    if n.string("navigation") == "focus" {
        return body;
    }
    let mut rows = vec![];
    let link = direct("RexVault").and_then(|v| v.children.iter().find(|c| c.kind == "VaultLink" && visible(c)));
    let vault_button = || Mark::NavigationAction(tr("Secrets Vault").into());
    if link.is_some_and(|c| c.string("position") == "top") {
        rows.push(Detail::Row(vec![vault_button()]));
    }
    for item in nav.children.iter().filter(|c| c.kind == "NavigationItem" && visible(c)).take(2) {
        let caption = item.string("label");
        if otalk_lang::library::valid_context_label(caption) {
            rows.push(Detail::Caption(caption.to_owned()));
        }
    }
    let mut footer = Vec::new();
    if n.string("navigation") != "activity"
        && let Some(sessions) = nav.children.iter().find(|item| item.kind == "NavigationItem" && visible(item) && item.string("key") == "sessions")
        && let Some(action) = sessions.children.iter().find(|c| c.kind == "NavigationAction" && visible(c) && c.string("command") == "app.add_host")
    {
        let label = action.string("label");
        if otalk_lang::library::valid_context_label(label) {
            let label = if label == "Add Host…" { tr("Add Host…").into() } else { olo_kit::SharedString::new(label) };
            footer.push(Mark::NavigationAction(label));
        }
    }
    if link.is_some_and(|c| c.string("position") != "top") {
        footer.push(vault_button());
    }
    if !footer.is_empty() {
        rows.push(Detail::Footer(footer));
    }
    if rows.is_empty() {
        return body;
    }
    let sidebar = if link.is_some() { Piece::RexNavigator(rows) } else { Piece::Panel(rows, 416) };
    Piece::Stack(true, vec![sidebar, body])
}

pub(super) fn padding(width: Pixels) -> f32 {
    if width >= px(2. * m::WINDOW_INSET + m::LABEL_ROW) { m::WINDOW_INSET } else { 4. }
}

fn bar(g: &mut Painter, b: Rect, p: &Palette, header: olo_rex::PaneHeader) {
    let width = f32::from(b.size.width);
    let font = style::ui_font(FontWeight::NORMAL);
    let ink = style::secondary_text(p);
    let mut room = width - 2. * m::WINDOW_INSET;
    let actions = header.preview(width);
    let mut buttons = Vec::with_capacity(actions.size_hint().1.unwrap_or_default());
    for (name, glyph) in actions {
        let size = if glyph.is_some() { GLYPH_BUTTON.0 } else { (f32::from(style::text_width(name, style::PLAIN_SIZE, font.clone())) / 2.).ceil() * 2. };
        room -= size + m::TIGHT;
        buttons.push((name, glyph, size));
    }
    style::fill_rect(g, b, style::c(p.panel_background));
    let edge = slice(b, false, f32::from(b.size.height) - 2., 2.);
    style::fill_rect(g, style::snap(g, edge), style::c(p.keyboard_navigation));
    let title = slice(b, true, m::WINDOW_INSET, room);
    style::label_fit(g, title.left(), title.center().y, style::Align::Left, tr("Terminal"), style::PLAIN_SIZE, style::ui_font(FontWeight::MEDIUM), style::c(p.panel_text), title.size.width);
    let mut x = m::WINDOW_INSET + room;
    for (name, glyph, size) in buttons {
        x += m::TIGHT;
        let cell = slice(b, true, x, size);
        let center = cell.center();
        match glyph {
            None => {
                style::label(g, cell.left(), center.y, style::Align::Left, name, style::PLAIN_SIZE, font.clone(), style::link_ink(p, p.panel_background));
            }
            Some(Glyph::Copy) => style::copy_mark(g, center, ink),
            Some(Glyph::SplitRight) => style::split_mark(g, center, false, ink),
            Some(Glyph::SplitDown) => style::split_mark(g, center, true, ink),
            Some(Glyph::Close) => style::close_mark(g, center, 7., ink),
            Some(Glyph::Minimize) => style::minimize_mark(g, center, 8., ink),
            Some(Glyph::Plus) => style::plus_mark(g, center, 9., 1., ink),
        }
        describe(g, cell, "Button", name, None);
        x += size;
    }
}

pub(super) fn paint(g: &mut Painter, mut b: Rect, p: &Palette, header: Option<olo_rex::PaneHeader>) {
    let height = m::LABEL_ROW + m::TIGHT;
    let row = m::LIST_ROW;
    if let Some(header) = header
        && b.size.height >= px(height + m::TEXT_INSET + row)
        && b.size.width >= px(2. * m::WINDOW_INSET + m::LABEL_ROW)
    {
        bar(g, slice(b, false, 0., height), p, header);
        b = slice(b, false, height, f32::from(b.size.height) - height);
    }
    let height = f32::from(b.size.height);
    let inset = (height - row).clamp(0., m::TEXT_INSET);
    let rows = ((height - inset) / row) as usize;
    let font = style::mono_font(FontWeight::NORMAL);
    let pad = px(padding(b.size.width));
    for (i, s) in ["$ printf 'Olo'", "Olo", "$ ▌"].iter().take(rows).enumerate() {
        let band = slice(b, false, inset + i as f32 * row, row);
        style::label_fit(g, band.left() + pad, band.center().y, style::Align::Left, *s, style::SMALL_SIZE, font.clone(), style::c(p.document_text), band.size.width - pad - pad);
    }
}

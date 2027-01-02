//! A sample follows the parts in the requested inspector page. It uses
//! fixed examples even when a document with the same title is open.

use super::*;

#[derive(Hash)]
pub(super) enum Detail {
    Heading(&'static str),
    Caption(String),
    Label(&'static str),
    Action(&'static str),
    Footer(Vec<Mark>),
    Toggle(&'static str, bool),
    Value(&'static str, String),
    Swatches(u8),
    LayerHeading,
    Group(Vec<Self>),
    Row(Vec<Mark>),
}

impl Detail {
    fn append(self, lines: &mut Vec<Self>) {
        match self {
            Self::Group(items) => {
                for item in items {
                    item.append(lines);
                }
            }
            item => lines.push(item),
        }
    }
}

impl Layout<'_> {
    pub(super) fn inspector(&mut self, n: &Node, depth: usize) -> Option<Piece> {
        // These pages occupy the same space. Show the page a new document
        // would use, or the first remaining page if an edit removed it.
        let page = match n.kind.as_str() {
            "VectorInspector" => Some(("VectorPanel", if self.mode.split(':').next() == Some("library") { "shapes" } else { "properties" })),
            "BitmapInspector" => Some(("BitmapPanel", "")),
            "ComparisonInspector" => Some(("ComparisonOptions", "")),
            _ => None,
        };
        let current = page.and_then(|(kind, selected)| {
            let mut candidates = n.children.iter().filter(|child| visible(child) && !child.children.is_empty());
            candidates.clone().find(|child| child.kind == kind && (selected.is_empty() || child.string("section") == selected)).or_else(|| candidates.next())
        });
        let mut lines = Vec::new();
        self.details(current.unwrap_or(n), depth, &mut lines);
        let minimum = match n.kind.as_str() {
            "FontPanel" => 592,
            "ComparisonInspector" => 578,
            _ => 0,
        };
        (!lines.is_empty()).then_some(Piece::Panel(lines, minimum))
    }

    fn details(&mut self, n: &Node, depth: usize, lines: &mut Vec<Detail>) {
        if self.remaining == 0 || depth > 16 || lines.len() >= 64 || !visible(n) {
            return;
        }
        self.remaining -= 1;
        let line = match n.kind.as_str() {
            // OTalk already translated the headings in this example.
            "Text" if n.flag("emphasis") => {
                let heading = n.string("content");
                otalk_lang::library::valid_context_label(heading).then(|| Detail::Caption(heading.to_owned()))
            }
            "VectorPanel" => Some(Detail::Heading(tr(match n.string("section") {
                "properties" => "Properties",
                "layers" => "Layers",
                "pages" => "Pages",
                "history" => "History",
                "shapes" => "Shapes",
                "templates" => "Templates",
                _ => return,
            }))),
            "TableNavigator" => Some(Detail::Group(vec![Detail::Heading(tr("Tables and views")), Detail::Label("flowers"), Detail::Label("species")])),
            _ => match self.provider {
                "draw" => draw::detail(n, self.mode),
                "recorder" => recorder::detail(n, self.mode),
                "tables" => tables::detail(n, self.mode),
                "compare" => compare::detail(n, self.mode),
                "databases" => databases::detail(n, self.mode),
                "fontbook" => fontbook::detail(n, self.mode),
                "paint" => paint::detail(n, self.mode),
                _ => None,
            }
            .or_else(|| plain(n).map(|mark| Detail::Row(vec![mark]))),
        };
        if let Some(line) = line {
            line.append(lines);
        }
        let start = lines.len();
        for child in n.children.iter().take(256) {
            if self.remaining == 0 || lines.len() >= 64 {
                break;
            }
            self.details(child, depth + 1, lines);
        }
        if n.kind == "Row" && lines.len() > start + 1 {
            let row: Option<Vec<_>> = lines[start..]
                .iter()
                .map(|d| match d {
                    Detail::Action(label) => Some(Mark::Action(label)),
                    Detail::Toggle(label, value) => Some(Mark::Toggle(label, *value)),
                    Detail::Row(marks) => match marks.as_slice() {
                        [mark] => Some(mark.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            if let Some(row) = row {
                lines.truncate(start);
                lines.push(Detail::Row(row));
            }
        }
    }
}

fn colors(g: &mut Painter, b: Rect, p: &Palette, rows: usize) {
    let step = (f32::from(b.size.width) / 8.).min(m::LIST_ROW);
    let palette = olo_paint::SWATCHES;
    let first = palette.len().saturating_sub(rows * 8);
    for (i, &[r, green, blue]) in palette.iter().skip(first).enumerate() {
        let row = slice(b, false, step * (i / 8) as f32, step);
        let chip = style::snap(g, slice(row, true, step * (i % 8) as f32, step).inset(px(1.)));
        style::fill_rect(g, chip, style::c([r, green, blue, 255]));
        style::frame_rect(g, chip, style::c(if first + i == 12 { p.keyboard_navigation } else { p.control_border }));
    }
}

pub(super) fn paint(g: &mut Painter, b: Rect, p: &Palette, items: &[Detail]) {
    let ink = style::c(p.panel_text);
    let width = f32::from(b.size.width);
    let column = slice(b, true, m::TIGHT * 0.5, width - m::TIGHT);
    let width = f32::from(column.size.width);
    let full = f32::from(column.size.height);
    // Reserve the footer before fitting the list, even in a short preview.
    let (items, footer) = match items {
        [rows @ .., Detail::Footer(buttons)] => {
            let h = strips::control_height(column, buttons);
            (rows, (h + m::TIGHT <= full).then_some((buttons, h)))
        }
        _ => (items, None),
    };
    let height = footer.map_or(full, |(_, h)| full - h - 2. * m::TIGHT);
    let mut top = 0.;
    olo_kit::review::own_grid(g, b);
    let mut previous_action = false;
    for item in items {
        let action = matches!(item, Detail::Action(_) | Detail::Row(_));
        if action && previous_action {
            top += m::TIGHT;
        }
        previous_action = action;
        let h = match item {
            Detail::Row(row) => {
                if top + m::CONTROL_HEIGHT > height {
                    break;
                }
                top += strips::controls(g, slice(column, false, top, height - top), p, row);
                continue;
            }
            Detail::Swatches(rows) => m::LIST_ROW * f32::from((*rows).clamp(1, 2)),
            Detail::Value(label, value) if measure(label) + measure(value) + 2. * m::SPACING > width => 2. * m::LIST_ROW,
            Detail::Action(_) => m::CONTROL_HEIGHT,
            _ => m::LIST_ROW,
        };
        if top + h > height {
            break;
        }
        let row = slice(column, false, top, h);
        top += h;
        match *item {
            Detail::Swatches(rows) => colors(g, row, p, rows.clamp(1, 2) as usize),
            Detail::LayerHeading => {
                let label = tr("Layers");
                let split = width - 2. * m::LIST_ROW;
                let buttons = split >= measure(label) + m::SPACING;
                let title = if buttons { slice(row, true, 0., split) } else { row };
                text(g, title, label, style::Align::Left, true, ink);
                describe(g, title, "Label", label, None);
                if buttons {
                    for (i, (name, glyph)) in [(tr("Add Layer"), "+"), (tr("Remove Layer"), "×")].into_iter().enumerate() {
                        let cell = slice(row, true, split + i as f32 * m::LIST_ROW, m::LIST_ROW);
                        text(g, cell, glyph, style::Align::Center, false, ink);
                        describe(g, cell, "Button", name, None);
                    }
                }
            }
            Detail::Caption(ref label) => {
                text(g, row, label, style::Align::Left, true, ink);
                describe(g, row, "Label", label, None);
            }
            Detail::Heading(label) | Detail::Label(label) => {
                text(g, row, label, style::Align::Left, matches!(item, Detail::Heading(_)), ink);
                describe(g, row, "Label", label, None);
            }
            Detail::Action(label) => strips::action(g, row, p, label),
            Detail::Toggle(label, checked) => strips::toggle(g, row, p, label, checked),
            Detail::Value(label, ref value) => {
                let split = if h > m::LIST_ROW { m::LIST_ROW } else { measure(label) + m::SPACING };
                let horizontal = h == m::LIST_ROW;
                let name = slice(row, horizontal, 0., split);
                let field = slice(row, horizontal, split, if horizontal { width - split } else { m::LIST_ROW });
                text(g, name, label, style::Align::Left, false, ink);
                text(g, field, value, if horizontal { style::Align::Right } else { style::Align::Left }, false, style::secondary_text(p));
                describe(g, row, "Label", label, Some(value));
            }
            Detail::Group(_) | Detail::Row(_) | Detail::Footer(_) => {}
        }
    }
    if let Some((buttons, h)) = footer {
        let y = full - h;
        style::hline(g, b.left(), b.right(), b.top() + px(y - m::TIGHT), style::shade(p, p.panel_background, 1.25));
        strips::controls(g, slice(column, false, y, h), p, buttons);
    }
}

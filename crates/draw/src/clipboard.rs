//! A cut becomes a document edit only after the clipboard accepts the
//! transferable data. The receiver chooses one bounded representation.

use super::{
    Workspace,
    document::{Board, Drawing, Frame, Ink, Kind, MAX_OBJECTS, Object, Pt, TypeStyle, valid_label},
    editing::Page,
    files::{Message, Operation, Reply},
    formats, storage,
};
use olo_kit::{ClipboardItem, Cx, clipboard};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const NATIVE: &str = "application/x-olo-draw-objects+json";
const SPECIMEN: &str = "application/x-olo-font-specimen+json";
const SVG: &str = "image/svg+xml";
const PNG: &str = "image/png";

// A horizontal connector has no geometric height. Its arrowhead and
// caption still need room in the image and SVG offered to other apps.
fn painted_bounds(board: &Board, i: usize) -> Frame {
    let o = &board.objects[i];
    let mut frame = board.object_frame(i);
    if o.kind.line() {
        let route = board.route_at(i);
        if o.kind.connector()
            && o.ink.width > 0
            && let [.., a, b] = route
        {
            for tip in super::document::arrowhead(*a, *b, o.ink.width) {
                frame = frame.union(Frame(tip, tip));
            }
        }
        if !o.label.is_empty() {
            let center = super::paths::midpoint(route);
            let dy = Pt::new(0., o.label_size() * 0.7);
            frame = frame.union(o.caption(center, 1.)).union(Frame(center - dy, center + dy));
        }
    }
    let margin = if o.kind == Kind::Image && o.angle == 0. { 0. } else { f32::from(o.ink.width) * 0.5 + 1. };
    let extra = Pt::new(margin, margin);
    let shadow = if o.ink.shadow { Pt::new(4., 5.) } else { Pt::default() };
    Frame(frame.0 - extra, frame.1 + extra + shadow)
}

fn representations(page: Page, stop: &AtomicBool) -> io::Result<ClipboardItem> {
    let mut board = page.subset();
    let data = serde_json::to_vec(&board)?;
    let frame = (0..board.objects.len()).map(|i| painted_bounds(&board, i)).reduce(Frame::union).ok_or_else(formats::invalid)?;
    let offset = Pt::default() - frame.0;
    let mut plain = Vec::new();
    let mut html = String::new();
    for o in &mut board.objects {
        o.translate(offset);
        if !o.label.is_empty() {
            plain.push(o.label.clone());
            let label = storage::escape(&o.label);
            let face = storage::font_attribute(o.text.family(), o.text.mono);
            let weight = o.text.weight();
            let size = o.nominal();
            let style = if o.text.italic { "italic" } else { "normal" };
            let [r, g, b] = o.ink.text(o.kind);
            html.push_str(&format!(r#"<p style="font-family:{face};font-size:{size}pt;font-weight:{weight};font-style:{style};color:#{r:02x}{g:02x}{b:02x}">{label}</p>"#));
        }
    }
    board.width = frame.size().x;
    board.height = frame.size().y;
    let svg = storage::svg(&board, false, true);
    let item = if plain.is_empty() { ClipboardItem::new_string(svg.clone()) } else { ClipboardItem::new_string(plain.join("\n")).and_data("text/html", html.into_bytes()) };
    let item = item.and_data(NATIVE, data).and_data(SVG, svg.into_bytes());
    storage::cancelled(stop)?;
    Ok(match formats::png(&board, true, stop) {
        Ok(png) => item.and_data(PNG, png),
        Err(_) => item,
    })
}

// Leave enough room for the face's measured advance and Draw's text inset.
fn text_object(label: &str, at: Pt, style: TypeStyle, ink: Ink) -> Option<Object> {
    if !valid_label(label) || label.trim().is_empty() || !style.valid() {
        return None;
    }
    let size = if style.size == 0 { 22. } else { f32::from(style.size) };
    let width = f32::from(olo_kit::style::text_width(label.to_owned(), size, style.font()));
    let frame = Pt::new((width / 0.95 + 12.).max(48.), (size * 1.7).max(36.));
    let mut o = Object::new(Kind::Text, ink, at, at + frame);
    o.label = label.to_owned();
    o.text = style;
    Some(o)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Specimen {
    version: u8,
    text: String,
    family: String,
    point_size: u16,
    weight: u16,
    italic: bool,
    mono: bool,
    color: [u8; 4],
}

fn specimen(bytes: &[u8]) -> Option<Board> {
    let s = serde_json::from_slice::<Specimen>(bytes).ok()?;
    if s.version != 1 || !(1..=1024).contains(&s.point_size) || !(1..=1000).contains(&s.weight) || s.family.trim().is_empty() {
        return None;
    }
    let [r, g, b, a] = s.color;
    let ink = Ink { width: 0, filled: false, stroke_rgb: Some([r, g, b]), opacity: ((u16::from(a) * 100 + 127) / 255) as u8, ..Ink::default() };
    let mut style = TypeStyle { family: s.family.trim().to_owned(), size: s.point_size, italic: s.italic, mono: s.mono, ..TypeStyle::default() };
    style.set_weight(s.weight);
    let mut board = Board::default();
    let mut top = 24.;
    for (row, line) in s.text.lines().enumerate() {
        if row >= 128 {
            return None;
        }
        if line.trim().is_empty() {
            top += f32::from(s.point_size) * 1.7;
            continue;
        }
        let label = text_object(line, Pt::new(24., top), style.clone(), ink)?;
        top = label.b.y;
        board.objects.push(label);
    }
    if board.objects.len() > 1 {
        for o in &mut board.objects {
            o.groups.push(1);
        }
    }
    (!board.objects.is_empty() && board.valid()).then_some(board)
}

/// Keep table cells as separate labelled shapes. A pasted range remains
/// a group until the person ungroups it to rearrange individual cells.
fn text_objects(bytes: &[u8], html: bool) -> Option<Board> {
    let source = std::str::from_utf8(bytes).ok()?;
    let mut board = Board::default();
    let mut top = 24.;
    let mut cell = |row: usize, col: usize, table: bool, label: &str, css: &str| -> Option<()> {
        if !valid_label(label) || row >= 128 || col >= 64 || board.objects.len() >= MAX_OBJECTS {
            return None;
        }
        if !table && label.trim().is_empty() {
            top += 36.;
            return Some(());
        }
        let mut ink = Ink { width: 1, color: 6, fill_rgb: Some([255; 3]), ..Ink::default() };
        let mut style = TypeStyle::default();
        if table {
            style.size = 15;
        }
        let mut weight = None;
        for rule in css.split(';') {
            if let Some((key, value)) = rule.split_once(':') {
                let value = value.trim();
                match key.trim() {
                    "font-family" => {
                        let name = value.split(',').next()?.trim().trim_matches(['\'', '"']);
                        if valid_label(name) {
                            style.family = name.trim().into();
                            style.mono = style.family.to_lowercase().contains("mono");
                        }
                    }
                    "font-size" if !table => {
                        let (amount, scale) = if let Some(n) = value.strip_suffix("pt") {
                            (n, 1.)
                        } else if let Some(n) = value.strip_suffix("px") {
                            (n, 0.75)
                        } else {
                            continue;
                        };
                        if let Ok(n) = amount.parse::<f32>()
                            && (1. ..=1024.).contains(&(n * scale))
                        {
                            style.size = (n * scale).round() as u16;
                        }
                    }
                    "font-weight" => {
                        weight = match value {
                            "bold" => Some(700),
                            "normal" => Some(400),
                            v => v.parse::<u16>().ok().filter(|w| (1..=1000).contains(w)),
                        }
                    }
                    "font-style" => style.italic = matches!(value, "italic" | "oblique"),
                    "color" => ink.stroke_rgb = super::inspector::parse_rgb(value),
                    "background-color" => ink.fill_rgb = super::inspector::parse_rgb(value),
                    _ => {}
                }
            }
        }
        if let Some(weight) = weight {
            style.set_weight(weight);
        }
        let o = if table {
            let at = Pt::new(24. + col as f32 * 144., 24. + row as f32 * 36.);
            let mut o = Object::new(Kind::Rectangle, ink, at, at + Pt::new(144., 36.));
            o.label = label.into();
            o.groups.push(1);
            o.text = style;
            o
        } else {
            let o = text_object(label, Pt::new(24., top), style, ink)?;
            top = o.b.y;
            o
        };
        board.objects.push(o);
        Some(())
    };
    if html {
        let xml = format!("<root>{}</root>", source.replace("<br>", " ").replace("&nbsp;", " "));
        let tree = roxmltree::Document::parse_with_options(&xml, roxmltree::ParsingOptions { allow_dtd: false, nodes_limit: 8192 }).ok()?;
        let text = |n: roxmltree::Node<'_, '_>| n.descendants().filter(|a| a.is_text()).filter_map(|a| a.text()).collect::<String>();
        let table = tree.descendants().any(|n| n.has_tag_name("tr"));
        let paragraphs = tree.descendants().any(|n| n.has_tag_name("p"));
        for (row, node) in tree
            .descendants()
            .filter(|n| {
                if table {
                    n.has_tag_name("tr")
                } else if paragraphs {
                    n.has_tag_name("p")
                } else {
                    n.has_tag_name("span") && !n.ancestors().skip(1).any(|a| a.has_tag_name("span"))
                }
            })
            .enumerate()
        {
            if table {
                for (col, n) in node.children().filter(|n| n.has_tag_name("td") || n.has_tag_name("th")).enumerate() {
                    cell(row, col, true, &text(n), n.attribute("style").unwrap_or_default())?;
                }
            } else {
                let mut css = node.attribute("style").unwrap_or_default().to_owned();
                if paragraphs
                    && let Some(span) = node.descendants().find(|n| n.has_tag_name("span"))
                    && let Some(extra) = span.attribute("style")
                {
                    css.push(';');
                    css.push_str(extra);
                }
                if node.descendants().any(|n| n.has_tag_name("b") || n.has_tag_name("strong")) {
                    css.push_str(";font-weight:bold");
                }
                if node.descendants().any(|n| n.has_tag_name("i") || n.has_tag_name("em")) {
                    css.push_str(";font-style:italic");
                }
                cell(row, 0, false, &text(node), &css)?;
            }
        }
    } else {
        let table = source.contains('\t');
        for (row, line) in source.lines().enumerate() {
            for (col, label) in line.split('\t').enumerate() {
                cell(row, col, table, label, "")?;
            }
        }
    }
    (!board.objects.is_empty() && board.valid()).then_some(board)
}

fn accept(mime: &str, bytes: Vec<u8>, stop: &AtomicBool) -> Option<Board> {
    storage::cancelled(stop).ok()?;
    match mime {
        SPECIMEN => specimen(&bytes),
        NATIVE => {
            let board = serde_json::from_slice::<Board>(&bytes).ok()?;
            if board.objects.is_empty() || !board.valid() || board.data_size() > 24 << 20 {
                return None;
            }
            let mut d = Drawing::default();
            d.pages[0] = Arc::new(board);
            formats::prepare(&d, stop).ok()?;
            Some((*d.pages[0]).clone())
        }
        SVG | PNG | "image/jpeg" | "image/webp" => formats::import(&bytes, mime == SVG, stop).ok(),
        _ => text_objects(&bytes, mime == "text/html"),
    }
}

impl Workspace {
    pub fn copy_objects(&mut self, cut: bool, cx: &mut Cx<Self>) {
        if self.editor.page.selection.is_empty() {
            return;
        }
        let page = self.editor.page.clone();
        let stop = self.begin(if cut { Operation::Cut } else { Operation::Copy }, cx);
        let to = cx.messenger();
        cx.work(
            move || representations(page, &stop).ok().filter(|_| !stop.load(Ordering::Acquire)),
            move |item| {
                if let Some(item) = item {
                    clipboard::write_then(item, move |ok| {
                        to.send(Message(Reply::Copied(ok)));
                    });
                } else {
                    to.send(Message(Reply::Copied(false)));
                }
                Message(Reply::ClipboardSent)
            },
        );
    }
    pub fn paste_objects(&mut self, image_only: bool, cx: &mut Cx<Self>) {
        if !self.editor.page.can_add() {
            return;
        }
        let stop = self.begin(Operation::Paste, cx);
        let to = cx.messenger();
        clipboard::paste_bounded_first(
            move |available| {
                [NATIVE, SPECIMEN, SVG, "text/html", PNG, "image/jpeg", "image/webp", "text/tab-separated-values", "text/plain;charset=utf-8", "text/plain"]
                    .into_iter()
                    .filter(|&m| (!image_only || matches!(m, PNG | "image/jpeg" | "image/webp")) && available.iter().any(|mime| mime == m))
                    .map(|m| (m, if m == SPECIMEN || m.starts_with("text/") { 65536 } else { storage::MAX_BYTES as usize }))
                    .collect()
            },
            move |mime, result| accept(mime, result.ok()?, &stop),
            move |board| {
                let error = if image_only { "Copy an image to paste here." } else { "Copy drawing objects, an image or text to paste here." };
                to.send(Message(Reply::Board(board.ok_or_else(|| io::Error::other(olo_kit::words::tr(error))))));
            },
        );
    }
}

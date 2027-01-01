//! A specimen using the kit’s two text faces. The selected face and
//! pins are examples, independent of the installed font collection.

use super::*;

const FIGURES: &str = "11.11   88.88   62.49";
const PANGRAM: &str = "Sphinx of black quartz, judge my vow.";
const FACES: [&str; 4] = ["Noto Sans · 400", "Noto Sans Mono · 400", "Noto Sans · 700", "Noto Sans Mono · 700"];
const BODY: &str = "From the ferry we could see the whole city. Sunlight reflected off the upper floors and the last of the fog lifted from the bay.";

pub(super) fn mark(n: &Node, mode: &str) -> Option<Mark> {
    use Mark::*;
    let editing = matches!(mode, "specimen" | "compare" | "pair" | "interface");
    Some(match n.kind.as_str() {
        "FontFacePicker" => Group(vec![FieldLabel(style::UI_FONT.into()), Space, Field("Regular".into()), Field("400".into())]),
        "SpecimenRole" if editing => Field(tr(if mode == "interface" { "Interface" } else { "Heading" }).into()),
        "SpecimenEditor" if editing => Field(tr(if mode == "interface" { "Open Recent" } else { PANGRAM }).into()),
        "SpecimenSize" if editing => Field(olo_kit::tr!("{} pt", if mode == "interface" { 14 } else { 28 })),
        "FontProofActions" => {
            let title = match mode {
                "compare:languages" => "Compare Languages",
                "compare:figures" => "Tabular Numbers",
                "pair:editorial" => "36 pt / 16 pt",
                _ => return None,
            };
            Group(vec![Text(tr(title).into()), Space, Action(tr("Cancel")), Action(tr("Use Sample"))])
        }
        "GlyphSearch" if mode == "glyphs" => Group(vec![Tool("←", false), Text("1 / 16".into()), Tool("→", false), Hint(tr("Name, character or U+0041"), tr("A or U+0041")), Action(tr("Find"))]),
        "FontFileName" if mode == "info" => Text("NotoSans[wght].ttf".into()),
        "FontStatus" if mode == "glyphs" => Text(tr("Click a character to copy it.").into()),
        "FontStatus" => Text(format!("{} · {}", tr("Olo"), olo_kit::tr!("{} glyphs", style::thousands(1824)))),
        "FontManagement" => Group(vec![Action(tr("Remove Font…")), Action(tr("Install Font…"))]),
        "FontScope" => Field(tr("All Fonts").into()),
        "FontSearch" => Field(tr("Find a font").into()),
        _ => return None,
    })
}

pub(super) fn detail(n: &Node, _mode: &str) -> Option<Detail> {
    use Detail::*;
    Some(match n.kind.as_str() {
        "FontPanel" => Heading(tr(match n.string("page") {
            "families" => "Families",
            "typography" => "Typography",
            "collections" => "Collections",
            "pins" => "Compare",
            "history" => "History",
            "filters" => "Filters",
            _ => return None,
        })),
        "FontScope" => Value(tr("All Fonts"), olo_kit::tr!("{} families", 3)),
        "FontSearch" => Label(tr("Find a font")),
        "FontList" => {
            let samples = n.flag("samples");
            Group(vec![
                Value(tr("Family"), tr("Styles").into()),
                Value(if samples { "Aa  Noto Sans" } else { style::UI_FONT }, "2".into()),
                Value(if samples { "Aa  Noto Sans Mono" } else { style::MONO_FONT }, "1".into()),
                Value(if samples { "Aa  Sora" } else { "Sora" }, "1".into()),
            ])
        }
        "VariationAxes" => Group(vec![Heading(style::UI_FONT), Value(tr("Weight"), "400".into())]),
        "OpenTypeFeatures" => Group(vec![
            Heading(tr("OpenType")),
            Toggle(tr("Ligatures"), true),
            Value(tr("Alternates"), tr("Default").into()),
            Value(tr("Numerals"), tr("Default").into()),
            Action(tr("Reset Typography")),
        ]),
        "FontFavorite" => Group(vec![Heading(style::UI_FONT), Toggle(tr("Favorite"), false)]),
        "FontCollections" => Group(vec![Action(tr("Add to Collection")), Action(tr("Add Tag")), Action(tr("Filter Families"))]),
        "PinnedFaces" => Group(vec![Action(tr("Pin Face")), Label(FACES[1]), Label(FACES[2]), Label(FACES[3]), Action(tr("Compare")), Action(tr("Pair"))]),
        "FontHistory" => Group(vec![Heading(tr("Undo")), Action(tr("Pin Face")), Action(tr("Change Size"))]),
        "FontClassFilter" => Value(tr("Class"), tr("All classes").into()),
        "FontWeightFilter" => Value(tr("Weight"), tr("All weights").into()),
        "FontLanguageFilter" => Value(tr("Language sample"), tr("All languages").into()),
        "FontGroupFilter" => Group(vec![Value(tr("Collection"), tr("All collections").into()), Value(tr("Tag"), tr("All tags").into()), Action(tr("Clear Filters"))]),
        _ => return None,
    })
}

#[derive(Hash)]
pub(super) enum Preview {
    Specimen,
    Compare(&'static str, usize),
    Pair(&'static str, u8),
    Interface,
    Glyphs,
    Info,
}

pub(super) fn scene(n: &Node, mode: &str) -> Option<Preview> {
    if !matches!(n.kind.as_str(), "FontProof" | "FontBrowser") {
        return None;
    }
    let columns = match n.number("columns").unwrap_or(4.) as usize {
        value @ 1..=4 => value,
        _ => return None,
    };
    Some(match mode {
        "specimen" => Preview::Specimen,
        "compare" => Preview::Compare(tr(PANGRAM), columns),
        "compare:languages" => Preview::Compare("Café Αθήνα Москва 東京", columns),
        "compare:figures" => Preview::Compare(FIGURES, columns),
        "pair" => Preview::Pair(tr(PANGRAM), 28),
        "pair:editorial" => Preview::Pair(tr("The night ferry"), 36),
        "interface" => Preview::Interface,
        "glyphs" => Preview::Glyphs,
        "info" => Preview::Info,
        _ => return None,
    })
}

// Shape the final size too. A proportional estimate can round up enough
// for label_fit to replace the last number with an ellipsis.
fn fit_size(text: &'static str, size: f32, room: f32, faces: &[olo_kit::Font]) -> f32 {
    let widest = |size| faces.iter().map(|font| f32::from(style::text_width(text, size, font.clone()))).fold(0., f32::max);
    let ratio = (room / widest(size).max(1.)).min(1.);
    let mut size = (size * ratio * 2.).floor() * 0.5;
    while size > style::SMALL_SIZE && widest(size) > room {
        size -= 0.5;
    }
    size.max(style::SMALL_SIZE)
}

impl Preview {
    pub(super) fn paint(&self, g: &mut Painter, b: Rect, p: &Palette) {
        use style::Align::{Center, Left, Right};
        let w = f32::from(b.size.width);
        let h = f32::from(b.size.height);
        if w < m::LIST_ROW || h < m::LIST_ROW {
            return;
        }
        let ink = style::c(p.document_text);
        let normal = style::ui_font(FontWeight::NORMAL);
        let line = |g: &mut Painter, r: Rect, s: &'static str, size: f32, font: olo_kit::Font| {
            if r.size.height < px(m::LABEL_ROW) || r.size.width < px(m::LABEL_ROW) {
                return;
            }
            let room = r.size.width - px(m::SPACING);
            let size = fit_size(s, size.min(f32::from(r.size.height) * 0.66), f32::from(room), std::slice::from_ref(&font));
            style::label_fit(g, r.center().x, r.center().y, Center, s, size, font, ink, room);
            describe(g, r, "Label", s, None);
        };
        let band = |top: f32, height: f32| slice(b, false, top, height.min((h - top).max(0.)));
        match *self {
            Self::Specimen => {
                // The sample lines are centred in the proof's own sunken pane.
                olo_kit::review::container(g, b);
                line(g, band(0., 46.), tr(PANGRAM), 28., normal.clone());
                line(g, band(46., 96.), "Aa Bb Gg", 64., normal.clone());
                for (i, s) in ["ABCDEFGHIJKLMNOPQRSTUVWXYZ", "abcdefghijklmnopqrstuvwxyz", "0123456789 & @ # % ? !"].into_iter().enumerate() {
                    line(g, band(142. + i as f32 * 36., 36.), s, 22., normal.clone());
                }
            }
            Self::Compare(sample, limit) => {
                // Keep all the faces on the same baseline and avoid leaving
                // one face alone under a row of three.
                let rows = FACES.len().div_ceil(((w / 172.) as usize).clamp(1, limit));
                let cols = FACES.len().div_ceil(rows);
                let pitch = (h / rows as f32).max(64.);
                let width = w / cols as f32;
                let fonts: [_; FACES.len()] = std::array::from_fn(|i| {
                    let weight = if i < 2 { FontWeight::NORMAL } else { FontWeight::BOLD };
                    let mut face = if i % 2 == 0 { style::ui_font(weight) } else { style::mono_font(weight) };
                    if sample == FIGURES {
                        face.features = olo_kit::FontFeatures(std::sync::Arc::new(vec![("tnum".into(), 1)]));
                    }
                    face
                });
                let room = width - 2. * m::SPACING;
                let size = fit_size(sample, 24., room, &fonts);
                let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
                let abc = fit_size(alphabet, 16., room, &fonts);
                olo_kit::review::own_grid(g, b);
                for (i, (title, face)) in FACES.into_iter().zip(fonts).enumerate() {
                    let y = (i / cols) as f32 * pitch;
                    let cell = |top, height| slice(band(y + top, height), true, (i % cols) as f32 * width, width);
                    let header = cell(0., m::LIST_ROW);
                    if header.size.height < px(m::LABEL_ROW) || cell(m::LIST_ROW, 42.).size.height < px(m::LABEL_ROW) {
                        break;
                    }
                    text(g, header, title, Center, true, ink);
                    describe(g, header, "Label", title, None);
                    line(g, cell(m::LIST_ROW, 42.), sample, size, face.clone());
                    if pitch >= 96. {
                        line(g, cell(62., 30.), alphabet, abc, face.clone());
                    }
                    if pitch >= 130. {
                        line(g, cell(92., 30.), "0123456789 & @ # % ? !", abc, face.clone());
                    }
                    if pitch >= 208. && room >= 140. {
                        let paragraph = olo_kit::para::Para::plain(tr(BODY), 16., face, ink, room, None);
                        if paragraph.h + 132. <= pitch && paragraph.w <= room {
                            let area = slice(cell(126., paragraph.h), true, m::SPACING, room);
                            paragraph.paint(g, area.origin);
                            describe(g, area, "Label", tr(BODY), None);
                        }
                    }
                }
            }
            Self::Pair(title, size) => {
                text(g, band(0., m::LIST_ROW), style::UI_FONT, Center, true, ink);
                line(g, band(m::LIST_ROW, 58.), title, size.into(), normal);
                text(g, band(86., m::LIST_ROW), style::MONO_FONT, Center, true, ink);
                let rows = ((h - 106.) / olo_kit::para::line_height(16.)) as usize;
                if rows > 0 && w >= 2. * m::SPACING {
                    let body = olo_kit::para::Para::plain(tr(BODY), 16., style::mono_font(FontWeight::NORMAL), ink, w - m::SPACING, Some(rows.min(8)));
                    body.paint(g, point(b.left() + px(m::TIGHT), b.top() + px(106.)));
                }
            }
            Self::Interface => {
                use olo_kit::widgets::{ControlState, button_face};
                let menu = band(0., m::CONTROL_HEIGHT);
                style::fill_rect(g, menu, style::c(p.menu_background));
                text(g, menu, &["File", "Edit", "View", "Window"].map(tr).join("    "), Left, false, style::c(p.menu_item_text));
                line(g, band(34., 30.), tr(BODY), 14., normal);
                if h >= 80. + m::CONTROL_HEIGHT && w >= m::BUTTON_MIN_WIDTH {
                    let width = w.min(m::BUTTON_MIN_WIDTH * 2.);
                    let button = slice(band(76., m::CONTROL_HEIGHT), true, (w - width) / 2., width);
                    button_face(g, button, ControlState { enabled: true, ..Default::default() });
                    text(g, button, tr("Open Recent"), Center, false, style::c(p.control_text));
                }
            }
            Self::Glyphs if h < 60. || w < 52. => line(g, b, "A   U+0041", 16., normal),
            Self::Glyphs => {
                let cols = (w / 52.).clamp(1., 12.) as usize;
                let width = w / cols as f32;
                for (i, ch) in ('A'..='Z').chain('a'..='z').chain('0'..='9').enumerate() {
                    let y = (i / cols) as f32 * 60.;
                    if y + 60. > h {
                        break;
                    }
                    let cell = slice(band(y, 60.), true, (i % cols) as f32 * width, width);
                    style::label_fit(g, cell.center().x, cell.top() + px(20.), Center, ch.to_string(), 24., normal.clone(), ink, cell.size.width);
                    text(g, slice(cell, false, 38., m::LABEL_ROW), &format!("U+{:04X}", ch as u32), Center, false, ink);
                }
            }
            Self::Info => {
                for (i, (name, value)) in
                    [("Source", tr("Olo")), ("Class", tr("Sans serif")), ("Character width", tr("Proportional")), ("Axis", "wght 100 … 900"), ("OpenType", "liga, tnum")].into_iter().enumerate()
                {
                    let row = band(i as f32 * m::LIST_ROW, m::LIST_ROW);
                    text(g, slice(row, true, 0., w * 0.5), tr(name), Left, true, ink);
                    text(g, slice(row, true, w * 0.5, w * 0.5), value, Right, false, ink);
                }
            }
        }
    }
}

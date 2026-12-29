//! Formatted text documents as paragraphs of styled spans, read from and
//! written to Word (.docx), OpenDocument text (.odt) and Rich Text Format
//! (.rtf) natively: zip and XML, and RTF's own words, in process. The model is what a word processor's paragraphs and
//! character styles are; an app turns it into its own and back
//! (StyledEdit's `convert.rs`).

use std::path::Path;

mod docx;
mod odt;
mod rtf;
mod xml;

/// What a paragraph is: body text, a title or heading, a quotation or
/// code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Body,
    Title,
    Heading1,
    Heading2,
    Heading3,
    Quote,
    Code,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

/// A paragraph's place in a list: numbered or bulleted, how deep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct List {
    pub numbered: bool,
    pub level: u8,
}

/// Word and RTF reserve list 1 for bullets. Each run of numbered
/// paragraphs gets a new list so numbering can restart in each cell.
#[derive(Default)]
struct Numbering {
    count: u32,
    active: bool,
    counts: [u32; 9],
}

impl Numbering {
    fn item(&mut self, list: Option<List>) -> Option<(u32, usize)> {
        let Some(list) = list else {
            self.active = false;
            return None;
        };
        let level = list.level.min(8) as usize;
        if !list.numbered {
            return Some((1, level));
        }
        if !self.active {
            self.active = true;
            self.count += 1;
            self.counts = [0; 9];
        }
        self.counts[level] += 1;
        self.counts[level + 1..].fill(0);
        Some((self.count + 1, level))
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Paragraph {
    pub kind: Kind,
    pub list: Option<List>,
    /// Indent levels outside a list (half an inch each in Word).
    pub indent: u8,
    pub align: Align,
    pub spans: Vec<Span>,
    /// Character formatting set on the paragraph break itself in RTF.
    /// A cell's final paragraph uses [`Table::ends`] instead.
    pub end: Option<Box<Span>>,
    /// A table here, in the flow of paragraphs, instead of text (its
    /// spans are empty).
    pub table: Option<Table>,
    /// Indents beyond the levels (a ruler's), in points: `left` added to
    /// `indent`'s, `first` the first line's further in from it, `right`
    /// from the text's right edge. (Outside lists: a list's indents are
    /// its levels'.)
    pub left: f32,
    pub first: f32,
    pub right: f32,
    /// Tab stops, in points from the text's left edge, left to right.
    pub tabs: Vec<Tab>,
    /// A picture here instead of text (its spans are empty), placed as
    /// the paragraph is aligned. A paragraph that is one picture and
    /// nothing else, in plain text and set only by its alignment, comes
    /// this way (`Document::tidy`); a picture among a paragraph's text,
    /// or a styled one, is a span's ([`Span::picture`]).
    pub picture: Option<Picture>,
}

/// A picture in the flow of paragraphs ([`Paragraph::picture`]): its file
/// as it is, and how big it is on the page.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Picture {
    /// The image file's bytes (PNG, JPEG, GIF, WebP, …; [`Picture::kind`]).
    pub data: Vec<u8>,
    /// Points across and down the page.
    pub width: f32,
    pub height: f32,
    /// What it shows, for whoever can't see it.
    pub alt: String,
}

impl Picture {
    /// Its type, from its first bytes: the file extension and media
    /// type, or None for a kind of file this doesn't know.
    pub fn kind(&self) -> Option<(&'static str, &'static str)> {
        kind_of_image(&self.data)
    }
}

/// An image file's size in pixels, from its header (PNG, JPEG, GIF,
/// WebP, BMP).
pub fn pixels(data: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| Some(u16::from_be_bytes([*data.get(i)?, *data.get(i + 1)?]) as u32);
    let le16 = |i: usize| Some(u16::from_le_bytes([*data.get(i)?, *data.get(i + 1)?]) as u32);
    let be32 = |i: usize| Some(u32::from_be_bytes(data.get(i..i + 4)?.try_into().ok()?));
    let le32 = |i: usize| Some(u32::from_le_bytes(data.get(i..i + 4)?.try_into().ok()?));
    match kind_of_image(data)?.0 {
        "png" => Some((be32(16)?, be32(20)?)),
        "gif" => Some((le16(6)?, le16(8)?)),
        "bmp" => Some((le32(18)?, le32(22)?.cast_signed().unsigned_abs())),
        "webp" => match data.get(12..16)? {
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let b = le32(21)?;
                Some(((b & 0x3fff) + 1, ((b >> 14) & 0x3fff) + 1))
            }
            b"VP8X" => {
                let w = le32(24)? & 0xff_ffff;
                let h = le32(27)? & 0xff_ffff;
                Some((w + 1, h + 1))
            }
            _ => None,
        },
        // JPEG: the first start-of-frame marker's.
        _ => {
            let mut i = 2;
            while i + 9 < data.len() {
                if data[i] != 0xff {
                    i += 1;
                    continue;
                }
                let marker = data[i + 1];
                if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
                    return Some((be16(i + 7)?, be16(i + 5)?));
                }
                if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
                    i += 2;
                    continue;
                }
                i += 2 + be16(i + 2)? as usize;
            }
            None
        }
    }
}

/// An image file's type from its first bytes: its extension and media
/// type.
pub fn kind_of_image(data: &[u8]) -> Option<(&'static str, &'static str)> {
    Some(match data {
        [0x89, b'P', b'N', b'G', ..] => ("png", "image/png"),
        [0xff, 0xd8, 0xff, ..] => ("jpeg", "image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => ("gif", "image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => ("webp", "image/webp"),
        [b'B', b'M', ..] => ("bmp", "image/bmp"),
        _ => return None,
    })
}

/// A tab stop: where, and how it lines up the text after a tab.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Tab {
    pub x: f32,
    pub align: TabAlign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabAlign {
    /// The text starts at it.
    #[default]
    Left,
    /// It is centred on it.
    Center,
    /// It ends at it.
    Right,
    /// Its decimal point is at it.
    Decimal,
}

/// A table: rows of cells, each cell paragraphs of its own (a table in
/// a cell comes in as its paragraphs). Rows can have different lengths.
/// Each cell has at least one paragraph (`Document::tidy`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Table {
    pub rows: Vec<Vec<Vec<Paragraph>>>,
    /// The first row is a header (repeated at the top of each page).
    pub header: bool,
    /// Each column's width, relative to the others (any unit); none:
    /// as wide as each other.
    pub widths: Vec<f32>,
    /// Each cell's end, by row and column, as a span with no text.
    /// RTF also keeps a link on the cell end itself. A program
    /// that keeps a row as one line gives it to the tab between two
    /// cells. RTF writes it in a group around the cell's `\cell` that
    /// starts again from `\plain`, Word as the cell's last paragraph
    /// mark. OpenDocument has no place for it. Empty when every end is
    /// plain (`Document::tidy`).
    pub ends: Vec<Vec<Span>>,
}

impl Table {
    pub fn columns(&self) -> usize {
        self.rows.iter().map(Vec::len).max().unwrap_or(0)
    }

    /// Each column's share of the table's width, adding up to 1.
    pub fn shares(&self) -> Vec<f32> {
        let n = self.columns().max(1);
        let sum: f32 = self.widths.iter().sum();
        if self.widths.len() == n && self.widths.iter().all(|w| *w > 0.0) { self.widths.iter().map(|w| w / sum).collect() } else { vec![1.0 / n as f32; n] }
    }

    /// Where each column ends across `total` (whole units, the last at
    /// `total`).
    pub fn edges(&self, total: u32) -> Vec<u32> {
        let mut at = 0.0;
        self.shares()
            .iter()
            .map(|s| {
                at += s;
                (at * total as f32).round().min(total as f32) as u32
            })
            .collect()
    }

    /// Each column's width across `total` (whole units, adding up to it).
    pub fn column_widths(&self, total: u32) -> Vec<u32> {
        let mut last = 0;
        self.edges(total)
            .into_iter()
            .map(|e| {
                let w = e - last;
                last = e;
                w
            })
            .collect()
    }

    /// A cell's text, its paragraphs a space apart.
    pub fn cell_text(cell: &[Paragraph]) -> String {
        cell.iter().map(|p| p.spans.iter().map(|s| s.text.as_str()).collect::<String>()).collect::<Vec<_>>().join(" ")
    }
}

/// Text in one style. Sizes are points; None leaves it to the
/// paragraph's kind.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Span {
    pub text: String,
    /// This text specifies its full style. A heading may turn bold off,
    /// for example, or a link may turn off its underline.
    pub exact: bool,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub size: Option<f32>,
    pub color: Option<[u8; 3]>,
    /// The font family, including named monospaced faces. Each format's
    /// default monospaced face reads back as `monospace` alone.
    pub font: Option<String>,
    /// Monospaced, in the writer's own monospaced family when `font` is
    /// none.
    pub monospace: bool,
    pub link: Option<String>,
    /// A picture in the line instead of text (the span's text is empty),
    /// in the span's style: a link's picture is part of the link.
    pub picture: Option<Picture>,
}

impl Span {
    /// Text in the same style and link (a picture span's picture is not
    /// copied).
    pub fn with_text(&self, text: impl Into<String>) -> Span {
        let Span { exact, bold, italic, underline, strike, size, color, ref font, monospace, ref link, .. } = *self;
        Span { text: text.into(), exact, bold, italic, underline, strike, size, color, font: font.clone(), monospace, link: link.clone(), picture: None }
    }

    /// Whether two spans have the same character formatting (their
    /// text, link and picture aside).
    fn same_format(&self, o: &Span) -> bool {
        (self.bold, self.italic, self.underline, self.strike, self.monospace) == (o.bold, o.italic, o.underline, o.strike, o.monospace)
            && self.size == o.size
            && self.color == o.color
            && self.font == o.font
    }

    /// Whether two spans of text look the same and link to the same
    /// place. A picture span is like no other.
    fn same_style(&self, o: &Span) -> bool {
        self.picture.is_none() && o.picture.is_none() && self.exact == o.exact && self.same_format(o) && self.link == o.link
    }

    /// Whether it has no character formatting of its own.
    fn plain(&self) -> bool {
        self.same_format(&Span::default())
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Document {
    pub paragraphs: Vec<Paragraph>,
    /// The font text without one of its own is set in (else the other
    /// program's default).
    pub font: Option<String>,
    /// What each page shows above and below its text: its left, centre
    /// and right parts, `{page}` and `{pages}` standing for the page's
    /// number and how many pages there are.
    pub header: [String; 3],
    pub footer: [String; 3],
    /// Whether the document has a header and footer at all, every part
    /// of them empty perhaps: an empty pair set on purpose stands for
    /// pages with no number where a program would print one.
    pub page_set: bool,
}

/// A piece of a header's or footer's part: text, or a field.
#[derive(Debug, PartialEq)]
pub(crate) enum Bit<'a> {
    Text(&'a str),
    Page,
    Pages,
}

/// `part` as its text and fields, in order.
pub(crate) fn bits(part: &str) -> Vec<Bit<'_>> {
    let mut out = Vec::new();
    let mut rest = part;
    while let Some(at) = rest.find('{') {
        let (field, len) = if rest[at..].starts_with("{pages}") {
            (Bit::Pages, 7)
        } else if rest[at..].starts_with("{page}") {
            (Bit::Page, 6)
        } else {
            out.push(Bit::Text(&rest[..=at]));
            rest = &rest[at + 1..];
            continue;
        };
        if at > 0 {
            out.push(Bit::Text(&rest[..at]));
        }
        out.push(field);
        rest = &rest[at + len..];
    }
    if !rest.is_empty() {
        out.push(Bit::Text(rest));
    }
    out
}

/// A header's or footer's text as read (its parts a tab apart, fields as
/// `{page}` and `{pages}`) made its three parts: one part alone goes where
/// its paragraph's alignment puts it.
pub(crate) fn parts(text: &str, align: Align) -> [String; 3] {
    let mut fields = text.split('\t');
    let first = fields.next().unwrap_or_default().to_owned();
    if let Some(center) = fields.next() {
        // Our page has three positions. Keep any extra text on the right.
        let right = fields.filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        return [first, center.to_owned(), right];
    }
    match align {
        Align::Center => [String::new(), first, String::new()],
        Align::Right => [String::new(), String::new(), first],
        _ => [first, String::new(), String::new()],
    }
}

impl Document {
    /// Write both parts when the user explicitly cleared the header and
    /// footer. Omitting both would restore the default page number.
    fn writes_page_part(&self, parts: &[String; 3]) -> bool {
        parts.iter().any(|s| !s.is_empty()) || (self.page_set && self.header.iter().chain(&self.footer).all(String::is_empty))
    }

    /// Neighbouring spans of the same style run together, empty ones go,
    /// and a paragraph holding a line break becomes two; tables' cells
    /// likewise, each row keeping its cells, every cell with a
    /// paragraph, column widths shares of the width (or none), cell ends
    /// one a cell (or none when all are plain), and a table with no rows
    /// gone. A picture span keeps its place and is never run together
    /// with another (one with no data goes); a paragraph that is one
    /// plain picture span and nothing else becomes a picture paragraph
    /// ([`Paragraph::picture`]), so each document has one form.
    pub fn tidy(&mut self) {
        self.paragraphs = tidy(std::mem::take(&mut self.paragraphs));
    }
}

fn tidy(paragraphs: Vec<Paragraph>) -> Vec<Paragraph> {
    let mut out = Vec::with_capacity(paragraphs.len());
    for mut p in paragraphs {
        // A picture: alone in its paragraph, which keeps its alignment.
        if let Some(picture) = p.picture.take() {
            if picture.data.is_empty() {
                continue;
            }
            out.push(Paragraph { picture: Some(picture), align: p.align, end: p.end, ..Paragraph::default() });
            continue;
        }
        if let Some(mut t) = p.table.take() {
            // Empty rows go, and their ends with them. (A table whose
            // ends are all plain has none to keep: nothing is made for it.)
            let mut ends = std::mem::take(&mut t.ends);
            let plain = |end: &Span| end.plain() && end.link.is_none();
            if ends.iter().flatten().all(plain) {
                ends.clear();
                t.rows.retain(|r| !r.is_empty());
            } else {
                ends.resize_with(t.rows.len(), Vec::new);
                (t.rows, ends) = std::mem::take(&mut t.rows).into_iter().zip(ends).filter(|(r, _)| !r.is_empty()).unzip();
            }
            if t.rows.is_empty() {
                continue;
            }
            let columns = t.columns();
            if t.widths.len() != columns || t.widths.iter().any(|w| w.is_nan() || *w <= 0.0) {
                t.widths.clear();
            }
            t.widths = if t.widths.is_empty() { Vec::new() } else { t.shares() };
            // Keep the style and link of each remaining cell end.
            if ends.iter().zip(&t.rows).any(|(row, cells)| row.iter().take(cells.len()).any(|e| !plain(e))) {
                for (row, cells) in ends.iter_mut().zip(&t.rows) {
                    row.resize_with(cells.len(), Span::default);
                    for end in row.iter_mut() {
                        (end.text, end.picture) = (String::new(), None);
                    }
                }
                t.ends = ends;
            }
            for row in &mut t.rows {
                for cell in row.iter_mut() {
                    *cell = tidy(std::mem::take(cell));
                    if cell.is_empty() {
                        cell.push(Paragraph::default());
                    }
                }
            }
            out.push(Paragraph { table: Some(t), ..Paragraph::default() });
            continue;
        }
        let spans = std::mem::take(&mut p.spans);
        let end = p.end.take();
        let mut cur = p.clone();
        for s in spans {
            // A picture: where it is, never run together with another.
            if let Some(picture) = &s.picture {
                if !picture.data.is_empty() {
                    cur.spans.push(Span { text: String::new(), ..s });
                }
                continue;
            }
            for (k, piece) in s.text.split('\n').enumerate() {
                if k > 0 {
                    out.push(lone_picture(std::mem::replace(&mut cur, Paragraph { spans: Vec::new(), ..p.clone() })));
                }
                if piece.is_empty() {
                    continue;
                }
                match cur.spans.last_mut() {
                    Some(last) if last.same_style(&s) => last.text.push_str(piece),
                    _ => cur.spans.push(s.with_text(piece)),
                }
            }
        }
        cur.end = end;
        out.push(lone_picture(cur));
    }
    out
}

/// A paragraph that is one plain picture span and nothing else, set only
/// by its alignment, as the picture paragraph it is written as.
fn lone_picture(mut p: Paragraph) -> Paragraph {
    let Paragraph { kind, list, indent, align, spans, table, left, first, right, tabs, picture, .. } = &p;
    let set_by_alignment_alone = *kind == Kind::Body && list.is_none() && *indent == 0 && table.is_none() && *left == 0.0 && *first == 0.0 && *right == 0.0 && tabs.is_empty() && picture.is_none();
    let plain_picture = |s: &Span| s.picture.is_some() && s.text.is_empty() && s.link.is_none() && s.plain();
    if set_by_alignment_alone
        && let [only] = spans.as_slice()
        && plain_picture(only)
    {
        let align = *align;
        let picture = p.spans.pop().and_then(|s| s.picture);
        return Paragraph { picture, align, end: p.end, ..Paragraph::default() };
    }
    p
}

/// What kind of file this is, by its name: "docx", "odt", "rtf" or None.
pub fn format_of(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "docx" => Some("docx"),
        "odt" => Some("odt"),
        "rtf" => Some("rtf"),
        _ => None,
    }
}

/// Read a Word, OpenDocument text or RTF file.
pub fn read(path: &Path) -> Result<Document, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    read_bytes(path, &bytes)
}

/// The document in `bytes`, read from a file named `path`: Word,
/// OpenDocument text or RTF, by the name's extension.
pub fn read_bytes(path: &Path, bytes: &[u8]) -> Result<Document, String> {
    match format_of(path) {
        Some("docx") => docx::read(bytes),
        Some("odt") => odt::read(bytes),
        Some("rtf") => rtf::read(bytes),
        _ => Err("This kind of document can't be read.".into()),
    }
}

/// Write a Word, OpenDocument text or RTF file (beside it, then over it).
pub fn write(path: &Path, doc: &Document) -> Result<(), String> {
    let bytes = match format_of(path) {
        Some("docx") => docx::write(doc)?,
        Some("odt") => odt::write(doc)?,
        Some("rtf") => rtf::write(doc)?,
        _ => return Err("This kind of document can't be written.".into()),
    };
    let dir = path.parent().ok_or("no folder")?;
    let name = path.file_name().ok_or("no name")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.saving"));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

pub use docx::{read as read_docx, write as write_docx};
pub use odt::{read as read_odt, write as write_odt};
pub use rtf::{MARK_LIMIT, NOT_RTF, Unmarked, check_mark, read as read_rtf, write as write_rtf};

#[cfg(test)]
mod tests {
    use super::*;

    /// A document using everything the model has.
    /// A picture: a 16-pixel icon, set at 48 points.
    pub(crate) fn printer() -> Picture {
        Picture { data: include_bytes!("../testdata/printer.png").to_vec(), width: 48.0, height: 48.0, alt: "A printer".into() }
    }

    #[test]
    fn pictures_kinds_and_sizes() {
        let p = printer();
        assert_eq!(p.kind(), Some(("png", "image/png")));
        assert_eq!(pixels(&p.data), Some((16, 16)));
        assert_eq!(kind_of_image(b"hello"), None);
    }

    pub(crate) fn sample() -> Document {
        let plain = Span::default();
        let p = |kind, spans: Vec<Span>| Paragraph { kind, spans, ..Default::default() };
        Document {
            paragraphs: vec![
                p(Kind::Title, vec![plain.with_text("A Title")]),
                p(Kind::Heading1, vec![plain.with_text("First & <best>")]),
                p(
                    Kind::Body,
                    vec![
                        plain.with_text("Some "),
                        Span { bold: true, ..plain.with_text("bold") },
                        plain.with_text(", "),
                        Span { italic: true, underline: true, ..plain.with_text("italic underlined") },
                        plain.with_text(" and "),
                        Span { strike: true, color: Some([0xc0, 0x10, 0x20]), size: Some(18.0), ..plain.with_text("red struck") },
                        plain.with_text("  two  spaces\tand a tab, "),
                        Span { link: Some("https://example.com/?a=1&b=2".into()), ..plain.with_text("a link") },
                        plain.with_text(" in "),
                        Span { font: Some("Noto Serif".into()), ..plain.with_text("serif") },
                        plain.with_text("."),
                    ],
                ),
                // Pictures in the text: plain, bold and a link's.
                p(
                    Kind::Body,
                    vec![
                        plain.with_text("A printer "),
                        Span { picture: Some(printer()), ..plain.clone() },
                        plain.with_text(" in the text, a bold one "),
                        Span { bold: true, picture: Some(printer()), ..plain.clone() },
                        plain.with_text(" and two links, one plain "),
                        Span { link: Some("https://example.com/printer".into()), picture: Some(printer()), ..plain.clone() },
                        plain.with_text(" and one blue and underlined of its own "),
                        Span { link: Some("https://example.com/printer".into()), picture: Some(printer()), color: Some([0, 0, 0xff]), underline: true, ..plain.clone() },
                        plain.with_text("."),
                    ],
                ),
                // A picture of its own size alone: a span still, not a
                // picture paragraph.
                p(Kind::Body, vec![Span { size: Some(12.0), picture: Some(printer()), ..plain.clone() }]),
                Paragraph { list: Some(List { numbered: false, level: 0 }), ..p(Kind::Body, vec![plain.with_text("bullet")]) },
                Paragraph { list: Some(List { numbered: true, level: 1 }), ..p(Kind::Body, vec![plain.with_text("numbered, deeper")]) },
                Paragraph { list: Some(List { numbered: false, level: 0 }), ..p(Kind::Body, vec![plain.with_text("bullet again")]) },
                p(Kind::Quote, vec![plain.with_text("A quotation.")]),
                p(Kind::Code, vec![Span { monospace: true, ..plain.with_text("let x = 1;") }]),
                // Pictures in code and a heading: plain, and bold of its own.
                p(Kind::Code, vec![Span { monospace: true, ..plain.with_text("draw(") }, Span { picture: Some(printer()), ..plain.clone() }, Span { monospace: true, ..plain.with_text(");") }]),
                p(
                    Kind::Heading2,
                    vec![plain.with_text("Plain "), Span { picture: Some(printer()), ..plain.clone() }, plain.with_text(" and bold "), Span { bold: true, picture: Some(printer()), ..plain.clone() }],
                ),
                Paragraph { align: Align::Center, ..p(Kind::Heading2, vec![plain.with_text("Centred")]) },
                Paragraph { indent: 2, align: Align::Justify, ..p(Kind::Body, vec![plain.with_text("Indented twice.")]) },
                Paragraph {
                    left: 18.0,
                    first: 36.0,
                    right: 9.0,
                    tabs: vec![
                        Tab { x: 144.0, align: TabAlign::Right },
                        Tab { x: 216.0, align: TabAlign::Decimal },
                        Tab { x: 288.0, align: TabAlign::Center },
                        Tab { x: 360.0, align: TabAlign::Left },
                    ],
                    ..p(Kind::Body, vec![plain.with_text("Ruled\t1\t2.5\tmid\tend")])
                },
                Paragraph {
                    table: Some(Table {
                        header: true,
                        widths: vec![0.75, 0.25],
                        rows: vec![
                            vec![vec![p(Kind::Body, vec![Span { bold: true, ..plain.with_text("Name") }])], vec![p(Kind::Body, vec![Span { bold: true, ..plain.with_text("Size") }])]],
                            vec![
                                vec![p(Kind::Body, vec![plain.with_text("first")]), p(Kind::Body, vec![plain.with_text("two paragraphs")])],
                                vec![Paragraph { align: Align::Right, ..p(Kind::Body, vec![plain.with_text("12")]) }],
                            ],
                            vec![vec![p(Kind::Body, vec![Span { italic: true, ..plain.with_text("second") }])], vec![p(Kind::Body, vec![])]],
                            vec![
                                vec![p(Kind::Body, vec![plain.with_text("Logo "), Span { picture: Some(printer()), ..plain.clone() }])],
                                vec![Paragraph { align: Align::Center, picture: Some(printer()), ..Default::default() }],
                            ],
                            vec![vec![p(Kind::Code, vec![Span { monospace: true, ..plain.with_text("let y = 2;") }])], vec![p(Kind::Heading1, vec![plain.with_text("Big")])]],
                        ],
                        // The header row's cells end in bold, as their
                        // text does. Then ends that a cell's own look
                        // could stand for: the body's size, the
                        // document's font, a plain end in code and a
                        // bold one in a heading.
                        ends: vec![
                            vec![Span { bold: true, ..plain.clone() }; 2],
                            vec![Span { size: Some(12.0), ..plain.clone() }, Span { font: Some("Noto Sans".into()), ..plain.clone() }],
                            vec![plain.clone(); 2],
                            vec![plain.clone(); 2],
                            vec![plain.clone(), Span { bold: true, ..plain.clone() }],
                        ],
                    }),
                    ..Default::default()
                },
                Paragraph { align: Align::Center, picture: Some(printer()), ..Default::default() },
                p(Kind::Heading3, vec![plain.with_text("Last")]),
                p(Kind::Body, vec![]),
            ],
            font: Some("Noto Sans".into()),
            header: ["Olo".into(), String::new(), "{page} of {pages}".into()],
            footer: [String::new(), "Page {page}".into(), String::new()],
            page_set: true,
        }
    }

    #[test]
    fn tidy_joins_and_splits() {
        let mut d = Document {
            paragraphs: vec![Paragraph { spans: vec![Span::default().with_text("a"), Span::default().with_text("b\nc"), Span { bold: true, ..Span::default().with_text("") }], ..Default::default() }],
            ..Default::default()
        };
        d.tidy();
        assert_eq!(d.paragraphs.len(), 2);
        assert_eq!(d.paragraphs[0].spans, vec![Span::default().with_text("ab")]);
        assert_eq!(d.paragraphs[1].spans, vec![Span::default().with_text("c")]);
    }

    /// The sample written to `$OLO_RICHTEXT_OUT/sample.docx`, `.odt` and `.rtf`,
    /// for opening in other programs (set to check them by hand).
    #[test]
    fn writes_samples() {
        let Some(dir) = std::env::var_os("OLO_RICHTEXT_OUT") else { return };
        let dir = std::path::PathBuf::from(dir);
        write(&dir.join("sample.docx"), &sample()).unwrap();
        write(&dir.join("sample.odt"), &sample()).unwrap();
        write(&dir.join("sample.rtf"), &sample()).unwrap();
    }

    /// The document at `$OLO_RICHTEXT_READ` as read, printed (set to see
    /// what another program's file comes in as).
    #[test]
    fn reads_named_file() {
        let Some(path) = std::env::var_os("OLO_RICHTEXT_READ") else { return };
        let doc = read(std::path::Path::new(&path)).unwrap();
        println!("font {:?}", doc.font);
        for p in &doc.paragraphs {
            println!("{:?} {:?} indent {} {:?}: {:?}", p.kind, p.list, p.indent, p.align, p.spans);
        }
    }

    #[test]
    fn docx_round_trip() {
        let doc = sample();
        let back = read_docx(&write_docx(&doc).unwrap()).unwrap();
        assert_eq!(back, doc);
    }

    #[test]
    fn adjacent_tables_keep_their_widths_short_rows_and_numbered_cells() {
        let p = |text: &str| Paragraph { spans: vec![Span::default().with_text(text)], ..Paragraph::default() };
        let numbered = |text| Paragraph { list: Some(List { numbered: true, level: 0 }), ..p(text) };
        let table = |header, widths, rows| Paragraph { table: Some(Table { header, widths, rows, ..Table::default() }), ..Paragraph::default() };
        let doc = Document {
            paragraphs: vec![
                table(true, vec![0.25, 0.75], vec![vec![vec![p("Header")]], vec![vec![numbered("one"), numbered("two")], vec![p("second cell")]]]),
                table(false, vec![0.5, 0.5], vec![vec![vec![p("left")], vec![numbered("one again")]], vec![vec![p("last")]]]),
            ],
            ..Document::default()
        };
        for (bytes, name) in [write_rtf(&doc), write_docx(&doc), write_odt(&doc)].into_iter().zip(["tables.rtf", "tables.docx", "tables.odt"]) {
            assert_eq!(read_bytes(Path::new(name), &bytes.unwrap()).unwrap().paragraphs, doc.paragraphs, "{name}");
        }
    }

    #[test]
    fn odt_round_trip() {
        let mut doc = sample();
        // (OpenDocument has no place for a cell's end.)
        for p in &mut doc.paragraphs {
            if let Some(t) = &mut p.table {
                t.ends.clear();
            }
            for pic in p.picture.iter_mut().chain(p.spans.iter_mut().filter_map(|s| s.picture.as_mut())) {
                pic.alt = "  A & B <printer>  ".into();
            }
        }
        let back = read_odt(&write_odt(&doc).unwrap()).unwrap();
        assert_eq!(back, doc);
    }

    /// `tidy` keeps the ends of the cells it keeps: a table cut to one
    /// column whose cut cell's end was bold has no ends, so tidying it
    /// again changes nothing.
    #[test]
    fn tidy_keeps_the_ends_of_the_cells_it_keeps() {
        let cell = vec![Paragraph { spans: vec![Span::default().with_text("A")], ..Default::default() }];
        let table = Table { rows: vec![vec![cell]], ends: vec![vec![Span::default(), Span { bold: true, ..Default::default() }]], ..Default::default() };
        let mut doc = Document { paragraphs: vec![Paragraph { table: Some(table), ..Default::default() }], ..Default::default() };
        doc.tidy();
        assert_eq!(doc.paragraphs[0].table.as_ref().expect("the table").ends, Vec::<Vec<Span>>::new());
    }

    /// Text made in a picture span's style and link (`with_text`, for a
    /// caption) is text: the picture isn't copied into it.
    #[test]
    fn text_in_a_pictures_style_is_text() {
        let link = Some("https://example.com/".to_owned());
        let picture = Span { bold: true, link: link.clone(), picture: Some(printer()), ..Default::default() };
        assert_eq!(picture.with_text("Caption"), Span { text: "Caption".into(), bold: true, link, ..Default::default() });
    }

    /// A Word or OpenDocument file with one of its parts (`name`) changed.
    fn rezipped(bytes: &[u8], name: &str, change: impl Fn(&str) -> String) -> Vec<u8> {
        use std::io::{Read as _, Write as _};
        let mut from = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut to = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for k in 0..from.len() {
            let mut file = from.by_index(k).unwrap();
            let part = file.name().unwrap().into_owned();
            let mut data = Vec::new();
            file.read_to_end(&mut data).unwrap();
            if part == name {
                data = change(std::str::from_utf8(&data).unwrap()).into_bytes();
            }
            to.start_file(part, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            to.write_all(&data).unwrap();
        }
        to.finish().unwrap().into_inner()
    }

    #[test]
    fn page_fields_keep_spaces_extra_text_and_an_explicitly_blank_page_number() {
        let mut doc = Document { page_set: true, header: [" A ".into(), " B ".into(), "C\tD".into()], footer: ["  ".into(), " {page} of {pages} ".into(), " Right  ".into()], ..Document::default() };
        for (bytes, name) in [write_rtf(&doc), write_docx(&doc), write_odt(&doc)].into_iter().zip(["page.rtf", "page.docx", "page.odt"]) {
            let back = read_bytes(Path::new(name), &bytes.unwrap()).unwrap();
            assert_eq!(back.header, [" A ", " B ", "C D"], "{name}");
            assert_eq!(back.footer, doc.footer, "{name}");
        }
        doc.header = Default::default();
        doc.footer = Default::default();
        assert!(read_docx(&write_docx(&doc).unwrap()).unwrap().page_set);
        assert!(read_odt(&write_odt(&doc).unwrap()).unwrap().page_set);
    }

    /// An OpenDocument header and footer with nothing in them, not even
    /// a paragraph, are set still: their pages print no number.
    #[test]
    fn an_empty_opendocument_header_is_set() {
        // (Each one's paragraph taken out: `<style:header/>`.)
        let emptied = |xml: &str, tag: &str| {
            let (before, rest) = xml.split_once(&format!("<style:{tag}>")).expect("one there");
            let (_, after) = rest.split_once(&format!("</style:{tag}>")).expect("its end");
            format!("{before}<style:{tag}/>{after}")
        };
        let odt = rezipped(&write_odt(&sample()).unwrap(), "styles.xml", |xml| emptied(&emptied(xml, "header"), "footer"));
        let doc = read_odt(&odt).unwrap();
        assert!(doc.page_set && doc.header.iter().chain(&doc.footer).all(String::is_empty), "{:?} {:?}", doc.header, doc.footer);
    }

    /// An OpenDocument picture outside any paragraph (anchored to the
    /// page) is kept, a paragraph of its own where it stands.
    #[test]
    fn an_opendocument_picture_on_the_page_is_kept() {
        let doc = Document {
            paragraphs: vec![Paragraph { picture: Some(printer()), ..Default::default() }, Paragraph { spans: vec![Span::default().with_text("After")], ..Default::default() }],
            ..Default::default()
        };
        let odt = rezipped(&write_odt(&doc).unwrap(), "content.xml", |xml| {
            let (before, rest) = xml.split_once("<draw:frame").expect("the picture");
            let (frame, after) = rest.split_once("</draw:frame>").expect("its end");
            let before = &before[..before.rfind("<text:p").expect("its paragraph")];
            let after = after.strip_prefix("</text:p>").expect("its paragraph's end");
            format!("{before}<draw:frame{}</draw:frame>{after}", frame.replace("as-char", "page"))
        });
        assert_eq!(read_odt(&odt).unwrap().paragraphs, doc.paragraphs);
    }

    #[test]
    fn word_text_boxes_keep_the_text_and_formatting_around_their_anchor() {
        let docx = rezipped(&write_docx(&Document::default()).unwrap(), "word/document.xml", |_| {
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
            <w:p><w:pPr><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>Before </w:t>
            <w:drawing><w:txbxContent>
              <w:p><w:r><w:t>Inside</w:t></w:r></w:p>
              <w:p><w:r><w:t>Second line</w:t></w:r></w:p>
            </w:txbxContent></w:drawing><w:t>after</w:t></w:r></w:p>
            <w:p><w:r><w:t>Next</w:t></w:r></w:p>
            </w:body></w:document>"#
                .into()
        });
        let paragraph = |text| Paragraph { spans: vec![Span::default().with_text(text)], ..Paragraph::default() };
        let outside = Paragraph { align: Align::Right, spans: vec![Span { bold: true, ..Span::default().with_text("Before after") }], ..Paragraph::default() };
        assert_eq!(read_docx(&docx).unwrap().paragraphs, [outside, paragraph("Inside"), paragraph("Second line"), paragraph("Next")]);
    }

    /// Word's record of what a run's, a paragraph mark's or a
    /// paragraph's formatting was before a tracked change
    /// (`w:rPrChange`, `w:pPrChange`) is history: the text, a cell's end
    /// and the paragraph read as they are now.
    #[test]
    fn word_formatting_history_is_left_out() {
        let doc = sample();
        let docx = rezipped(&write_docx(&doc).unwrap(), "word/document.xml", |xml| {
            let change = "w:id=\"1\" w:author=\"A\" w:date=\"2026-12-01T00:00:00Z\"";
            assert!(xml.contains("<w:b/></w:rPr>") && xml.contains("</w:pPr>"));
            xml.replace("<w:b/></w:rPr>", &format!("<w:b/><w:rPrChange {change}><w:rPr><w:b w:val=\"0\"/></w:rPr></w:rPrChange></w:rPr>"))
                .replace("</w:pPr>", &format!("<w:pPrChange {change}><w:pPr><w:pStyle w:val=\"Heading1\"/><w:jc w:val=\"right\"/></w:pPr></w:pPrChange></w:pPr>"))
        });
        assert_eq!(read_docx(&docx).unwrap(), doc);

        let docx =
            rezipped(&docx, "word/header1.xml", |_| r#"<w:hdr><w:p><w:pPr><w:pPrChange><w:pPr><w:jc w:val="right"/></w:pPr></w:pPrChange></w:pPr><w:r><w:t>Left</w:t></w:r></w:p></w:hdr>"#.into());
        assert_eq!(read_docx(&docx).unwrap().header, ["Left", "", ""]);
    }
}

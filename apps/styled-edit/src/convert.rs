//! Documents to and from other formats: Markdown in (Import…) and out,
//! HTML out (Export). Each works on the text, its runs and its paragraphs
//! (a paragraph a line), so it can run on a worker with a copy of them.

use std::ops::Range;

use crate::doc::{Align, DEFAULT_SIZE, Kind, List, MONOSPACE, Para, Row, Run, Style, Tab, TabAlign};

/// Links' colour, as Import sets it.
pub(crate) const LINK: [u8; 3] = [0x1f, 0x5f, 0xc4];

/// A Markdown document as text, runs and paragraphs.
#[cfg(test)]
pub fn from_markdown(source: &str) -> (String, Vec<Run>, Vec<Para>) {
    from_markdown_in(source, None)
}

/// [`from_markdown`], its pictures' paths (where they're relative) from
/// folder `dir` (the file's): each one there goes in, its alt text its
/// description. On a worker (a picture's size is read from it).
/// What a document shown as Markdown or source code is printed and
/// exported as (its text is its own; it's set as it looks).
#[derive(Clone, Debug)]
pub enum Source {
    /// Markdown, its pictures from this folder.
    Markdown(Option<std::path::PathBuf>),
    /// Source code in this language.
    Code(&'static olo_kit::code::Language),
}

/// `text`, shown as `source`, as a styled document: Markdown as it looks
/// (`from_markdown_in`), code in the monospaced face coloured by its
/// syntax (the light look's colours, as on paper). On a worker: code is
/// parsed here (a second for 100,000 lines).
pub fn styled_copy(text: &str, source: &Source) -> (String, Vec<Run>, Vec<Para>) {
    match source {
        Source::Markdown(dir) => from_markdown_in(text, dir.as_deref()),
        Source::Code(lang) => {
            let base = Style { family: crate::doc::MONOSPACE.into(), size: 10.0, ..Style::default() };
            let paper = olo_theme::Palette::light();
            let mut hl = olo_kit::code::syntax::Highlighter::new(lang);
            if let Some(job) = hl.job(text) {
                hl.done(job.run());
            }
            let mut runs: Vec<Run> = Vec::new();
            let mut push = |len: usize, color: Option<[u8; 3]>| {
                if len == 0 {
                    return;
                }
                match runs.last_mut() {
                    Some(r) if r.style.color == color => r.len += len,
                    _ => runs.push(Run { len, style: Style { color, ..base.clone() } }),
                }
            };
            let mut found = Vec::new();
            let mut at = 0;
            for line in text.split_inclusive('\n') {
                hl.classes(text, at..at + line.len(), &mut found);
                let mut k = 0;
                for (r, class) in &found {
                    push(r.start - k, None);
                    let [cr, cg, cb, _] = paper.syntax(*class);
                    push(r.len(), Some([cr, cg, cb]));
                    k = r.end;
                }
                push(line.len() - k, None);
                at += line.len();
            }
            let paras = vec![Para::default(); text.split('\n').count()];
            (text.to_owned(), runs, paras)
        }
    }
}

pub fn from_markdown_in(source: &str, dir: Option<&std::path::Path>) -> (String, Vec<Run>, Vec<Para>) {
    markdown(source, dir, None)
}

fn markdown(source: &str, dir: Option<&std::path::Path>, mut unread: Option<&mut Vec<String>>) -> (String, Vec<Run>, Vec<Para>) {
    use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
    // The picture being read: its file, and its alt text so far.
    let mut image: Option<(String, String)> = None;
    let mut b = Builder::default();
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_GFM;
    // Lists open (numbered or not), quotes open, inline styles on.
    let mut lists: Vec<bool> = Vec::new();
    let mut quotes = 0;
    let (mut bold, mut italic, mut strike) = (0, 0, 0);
    let mut links: Vec<String> = Vec::new();
    let mut code_block = false;
    let mut in_cell = false;
    let mut in_head = false;
    for e in Parser::new_ext(source, options) {
        match e {
            Event::Start(Tag::Heading { level, .. }) => {
                b.start(Para {
                    kind: match level {
                        HeadingLevel::H1 => Kind::Heading1,
                        HeadingLevel::H2 => Kind::Heading2,
                        _ => Kind::Heading3,
                    },
                    ..Para::default()
                });
            }
            Event::Start(Tag::Paragraph) => {
                // An item's first paragraph is the item itself.
                if !b.open {
                    b.start(Para { kind: if quotes > 0 { Kind::Quote } else { Kind::Body }, level: lists.len() as u8, ..Para::default() });
                }
            }
            Event::Start(Tag::Item) => {
                let numbered = lists.last().copied().unwrap_or(false);
                b.start(Para {
                    list: if numbered { List::Number } else { List::Bullet },
                    level: lists.len().saturating_sub(1) as u8,
                    kind: if quotes > 0 { Kind::Quote } else { Kind::Body },
                    ..Para::default()
                });
            }
            Event::Start(Tag::List(start)) => {
                b.end();
                lists.push(start.is_some());
            }
            Event::End(TagEnd::List(_)) => {
                b.end();
                lists.pop();
            }
            Event::Start(Tag::BlockQuote(_)) => {
                b.end();
                quotes += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                b.end();
                quotes -= 1;
            }
            Event::Start(Tag::CodeBlock(_)) => {
                b.end();
                code_block = true;
            }
            Event::End(TagEnd::CodeBlock) => {
                b.end();
                code_block = false;
            }
            Event::End(TagEnd::Heading(_) | TagEnd::Paragraph | TagEnd::Item | TagEnd::TableRow | TagEnd::TableHead) => b.end(),
            // A table's rows (its head the header, bold as GitHub shows it).
            Event::Start(Tag::TableHead) => {
                b.start(Para { row: Some(Row { header: true, ..Row::default() }), ..Para::default() });
                in_cell = false;
                in_head = true;
            }
            Event::Start(Tag::TableRow) => {
                b.start(Para { row: Some(Row::default()), ..Para::default() });
                in_cell = false;
                in_head = false;
            }
            Event::Start(Tag::TableCell) => {
                if in_cell {
                    b.push("\t", &Style::default());
                }
                in_cell = true;
            }
            Event::Start(Tag::Emphasis) => italic += 1,
            Event::End(TagEnd::Emphasis) => italic -= 1,
            Event::Start(Tag::Strong) => bold += 1,
            Event::End(TagEnd::Strong) => bold -= 1,
            Event::Start(Tag::Strikethrough) => strike += 1,
            Event::End(TagEnd::Strikethrough) => strike -= 1,
            Event::Start(Tag::Image { dest_url, .. }) => image = Some((dest_url.to_string(), String::new())),
            Event::Text(t) if image.is_some() => {
                if let Some((_, alt)) = &mut image {
                    alt.push_str(&t);
                }
            }
            Event::End(TagEnd::Image) => {
                let Some((url, alt)) = image.take() else { continue };
                // A file here (not a web address), as big as it is, its
                // name's %XX read back (as the Markdown window reads it).
                let Some(path) = crate::markdown_picture(&url, dir) else { continue };
                if let Some(size) = crate::pictures::natural_size(&path) {
                    let (width, height) = crate::pictures::fit(size, 468.0, 600.0);
                    let picture = crate::doc::Picture { path, width, height, alt };
                    let style = Style { picture: Some(picture), ..b.base() };
                    b.text(&olo_kit::editor::PICTURE.to_string(), &style);
                } else if let Some(unread) = &mut unread {
                    unread.push(crate::file_name(&path));
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => links.push(dest_url.to_string()),
            Event::End(TagEnd::Link) => {
                links.pop();
            }
            Event::Text(t) if code_block => {
                // A line a paragraph, set as code.
                let mut s = Style::default();
                Kind::Code.apply(&mut s);
                for line in t.strip_suffix('\n').unwrap_or(&t).split('\n') {
                    b.start(Para { kind: Kind::Code, level: lists.len() as u8, ..Para::default() });
                    b.text(line, &s);
                }
            }
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => {
                let mut s = b.base();
                s.bold |= bold > 0 || (in_head && b.para.row.is_some());
                s.italic |= italic > 0;
                s.strikeout |= strike > 0;
                if let Some(url) = links.last() {
                    s.underline = true;
                    s.color = Some(LINK);
                    s.link = Some(url.clone());
                }
                b.text(&t, &s);
            }
            Event::Code(t) => {
                // (With the marks in force, as any text: code in bold or
                // in a link is bold or linked.)
                let mut s = b.base();
                s.family = MONOSPACE.into();
                s.bold |= bold > 0 || (in_head && b.para.row.is_some());
                s.italic |= italic > 0;
                s.strikeout |= strike > 0;
                if let Some(url) = links.last() {
                    s.underline = true;
                    s.color = Some(LINK);
                    s.link = Some(url.clone());
                }
                b.text(&t, &s);
            }
            Event::TaskListMarker(done) => b.text(if done { "☑ " } else { "☐ " }, &b.base()),
            Event::SoftBreak => b.text(" ", &b.base()),
            Event::HardBreak => {
                let p = b.para.clone();
                b.end();
                b.start(p);
            }
            Event::Rule => {
                b.start(Para { align: Some(Align::Center), ..Para::default() });
                b.text("* * *", &Style::default());
                b.end();
            }
            _ => {}
        }
    }
    b.end();
    b.finish()
}

/// Paragraphs and runs as they are made.
#[derive(Default)]
struct Builder {
    text: String,
    runs: Vec<Run>,
    paras: Vec<Para>,
    /// The paragraph being filled, and that one is.
    para: Para,
    open: bool,
    /// An explicit style on the break before the next paragraph.
    break_style: Option<Style>,
    /// StyledEdit saves the full style of each picture and cell end.
    own_rtf: bool,
}

impl Builder {
    fn start(&mut self, para: Para) {
        self.end();
        if !self.paras.is_empty() {
            // A break without its own style inherits the preceding text.
            let style = self.break_style.take().unwrap_or_else(|| self.runs.last().map(|r| Style { picture: None, ..r.style.clone() }).unwrap_or_default());
            self.push("\n", &style);
        }
        self.para = para.clone();
        self.paras.push(para);
        self.open = true;
    }

    fn end(&mut self) {
        self.open = false;
    }

    /// The style the paragraph's kind gives its text.
    fn base(&self) -> Style {
        base(self.para.kind)
    }

    /// Only inherited styles take their paragraph's bold, italic and
    /// font defaults or their link's colour and underline.
    fn styled(&self, sp: &olo_richtext::Span) -> Style {
        let whole = sp.exact || (self.own_rtf && sp.text.is_empty());
        let mut s = match whole {
            true => Style { size: self.base().size, ..Style::default() },
            false => self.base(),
        };
        s.bold |= sp.bold;
        s.italic |= sp.italic;
        s.underline |= sp.underline;
        s.strikeout |= sp.strike;
        if let Some(size) = sp.size {
            s.size = size;
        }
        if let Some(f) = &sp.font {
            s.family = f.clone();
        } else if sp.monospace {
            s.family = MONOSPACE.into();
        }
        s.color = sp.color.or(s.color);
        if let Some(url) = &sp.link {
            if !whole {
                s.underline = true;
                s.color = s.color.or(Some(LINK));
            }
            s.link = Some(url.clone());
        }
        s
    }

    fn text(&mut self, t: &str, style: &Style) {
        if !self.open {
            let kind = if self.para.kind == Kind::Code { Kind::Body } else { self.para.kind };
            self.start(Para { kind, ..Para::default() });
        }
        // A tab in cell text is a space, even in a run of its own.
        // Only the boundary between cells gets a literal tab.
        if self.para.row.is_some() && t.contains('\t') {
            self.push(&t.replace('\t', " "), style);
        } else {
            self.push(t, style);
        }
    }

    fn push(&mut self, t: &str, style: &Style) {
        if t.is_empty() {
            return;
        }
        self.text.push_str(t);
        match self.runs.last_mut() {
            Some(r) if r.style == *style => r.len += t.len(),
            _ => self.runs.push(Run { len: t.len(), style: style.clone() }),
        }
    }

    fn finish(mut self) -> (String, Vec<Run>, Vec<Para>) {
        if self.paras.is_empty() {
            self.paras.push(Para::default());
        }
        (self.text, self.runs, self.paras)
    }
}

/// `doc` with `page`'s header and footer.
pub fn with_page(doc: olo_richtext::Document, page: Option<&crate::doc::Page>) -> olo_richtext::Document {
    match page {
        Some(p) => olo_richtext::Document { header: p.header.clone(), footer: p.footer.clone(), page_set: true, ..doc },
        None => doc,
    }
}

/// The header and footer `doc`'s pages have, if any (empty ones set on
/// purpose too: their pages print no number).
pub fn page_of(doc: &olo_richtext::Document) -> Option<crate::doc::Page> {
    let any = doc.page_set || doc.header.iter().chain(&doc.footer).any(|p| !p.is_empty());
    any.then(|| crate::doc::Page { header: doc.header.clone(), footer: doc.footer.clone() })
}

/// A Word, OpenDocument or Rich Text document (`olo_richtext`) as text,
/// runs and paragraphs, its pictures kept as files till the document is
/// saved (`pictures::hold`). A picture that can't be kept is an error
/// (`pictures::NotStored`): a document opened without it would be saved
/// without it, with nothing said. On a worker.
pub fn from_rich(doc: olo_richtext::Document) -> std::io::Result<(String, Vec<Run>, Vec<Para>)> {
    read_rich(doc, false)
}

/// Read a Rich Text file whose StyledEdit mark still matches. Older files
/// have full styles on pictures and cell ends but inherited styles on text.
pub fn from_own_rich(doc: olo_richtext::Document) -> std::io::Result<(String, Vec<Run>, Vec<Para>)> {
    read_rich(doc, true)
}

fn read_rich(doc: olo_richtext::Document, own_rtf: bool) -> std::io::Result<(String, Vec<Run>, Vec<Para>)> {
    let mut b = Builder { own_rtf, ..Builder::default() };
    for p in doc.paragraphs {
        match &p.table {
            // A table: its rows, each cell's paragraphs a space apart
            // (none beside a picture, which is a paragraph of its own
            // there, as in its text), and the tab after a cell in its
            // end's style (`Table::ends`).
            Some(t) => {
                for (r, row) in t.rows.iter().enumerate() {
                    let layout = row.first().and_then(|cell| cell.first()).map(rich_para).unwrap_or_default();
                    b.start(Para { row: Some(Row { header: r == 0 && t.header, columns: t.widths.clone() }), ..layout });
                    for (c, cell) in row.iter().enumerate() {
                        if c > 0 {
                            let s = match t.ends.get(r).and_then(|ends| ends.get(c - 1)) {
                                Some(end) => b.styled(end),
                                None => b.base(),
                            };
                            b.push("\t", &s);
                        }
                        for (k, cp) in cell.iter().enumerate() {
                            if k > 0 && cp.picture.is_none() && cell[k - 1].picture.is_none() {
                                let s = b.base();
                                b.text(" ", &s);
                            }
                            match &cp.picture {
                                Some(pic) => {
                                    let s = b.base();
                                    rich_picture(&mut b, pic, s)?;
                                }
                                None => rich_spans(&mut b, &cp.spans)?,
                            }
                        }
                    }
                    // StyledEdit writes the row's newline on its last
                    // cell end. Older files left that end unstyled.
                    if own_rtf && let Some(end) = t.ends.get(r).and_then(|ends| ends.last()).filter(|e| e.size.is_some()) {
                        b.break_style = Some(b.styled(end));
                    }
                }
            }
            None => {
                b.start(rich_para(&p));
                match &p.picture {
                    Some(pic) => {
                        let s = b.base();
                        rich_picture(&mut b, pic, s)?;
                    }
                    None => rich_spans(&mut b, &p.spans)?,
                }
                b.break_style = p.end.as_deref().map(|end| b.styled(end));
            }
        }
    }
    Ok(b.finish())
}

/// An `olo_richtext` picture as the picture character in `style`, its
/// bytes kept as a file.
fn rich_picture(b: &mut Builder, pic: &olo_richtext::Picture, style: Style) -> std::io::Result<()> {
    let path = crate::pictures::hold_read(&pic.data)?;
    let picture = crate::doc::Picture { path, width: pic.width, height: pic.height, alt: pic.alt.clone() };
    b.text(&olo_kit::editor::PICTURE.to_string(), &Style { picture: Some(picture), ..style });
    Ok(())
}

/// An `olo_richtext` paragraph's setting as StyledEdit's.
fn rich_para(p: &olo_richtext::Paragraph) -> Para {
    use olo_richtext as rt;
    let kind = match p.kind {
        rt::Kind::Body => Kind::Body,
        rt::Kind::Title => Kind::Title,
        rt::Kind::Heading1 => Kind::Heading1,
        rt::Kind::Heading2 => Kind::Heading2,
        rt::Kind::Heading3 => Kind::Heading3,
        rt::Kind::Quote => Kind::Quote,
        rt::Kind::Code => Kind::Code,
    };
    let align = match p.align {
        rt::Align::Left => None,
        rt::Align::Center => Some(Align::Center),
        rt::Align::Right => Some(Align::Right),
        rt::Align::Justify => Some(Align::Justify),
    };
    let (list, level) = match p.list {
        Some(l) => (if l.numbered { List::Number } else { List::Bullet }, l.level),
        None => (List::None, p.indent),
    };
    let tabs = p
        .tabs
        .iter()
        .map(|t| Tab {
            x: t.x,
            align: match t.align {
                rt::TabAlign::Left => TabAlign::Left,
                rt::TabAlign::Center => TabAlign::Center,
                rt::TabAlign::Right => TabAlign::Right,
                rt::TabAlign::Decimal => TabAlign::Decimal,
            },
        })
        .collect();
    Para { kind, list, level: level.min(crate::doc::MAX_LEVEL), align, row: None, left: p.left, first: p.first, right: p.right, tabs }
}

/// `olo_richtext` spans as text in StyledEdit's styles (on the
/// paragraph's own), a picture among them as a picture in its span's.
fn rich_spans(b: &mut Builder, spans: &[olo_richtext::Span]) -> std::io::Result<()> {
    for sp in spans {
        let s = b.styled(sp);
        match &sp.picture {
            Some(pic) => rich_picture(b, pic, s)?,
            None => b.text(&sp.text, &s),
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn to_rich(text: &str, runs: &[Run], paras: &[Para], align: Align) -> olo_richtext::Document {
    to_rich_whole(text, runs, paras, align).expect("every picture in the document")
}

/// Word, OpenDocument and Rich Text need every picture. Report any
/// local files Markdown couldn't size as well as those that fail to decode.
pub fn rich_source(text: &str, source: &Source) -> Result<olo_richtext::Document, Vec<String>> {
    let mut unread = Vec::new();
    let (text, runs, paras) = match source {
        Source::Markdown(dir) => markdown(text, dir.as_deref(), Some(&mut unread)),
        Source::Code(_) => styled_copy(text, source),
    };
    rich_document(&text, &runs, &paras, Align::Left, unread)
}

/// The styled document with every picture read whole, or the names of
/// the pictures that couldn't be read. On a worker.
pub fn to_rich_whole(text: &str, runs: &[Run], paras: &[Para], align: Align) -> Result<olo_richtext::Document, Vec<String>> {
    rich_document(text, runs, paras, align, Vec::new())
}

fn rich_document(text: &str, runs: &[Run], paras: &[Para], align: Align, mut unread: Vec<String>) -> Result<olo_richtext::Document, Vec<String>> {
    use olo_richtext as rt;
    // Text in the system font is in Olo's.
    let mut doc = rt::Document { font: olo_kit::palette::fonts::UI.first().map(|f| f.to_string()), ..rt::Document::default() };
    // `r` as its spans: its text in its styles, and each picture where
    // it is, a span of its own in its run's style (Word, OpenDocument and
    // RTF keep a picture in the line). A picture whose file can't be read
    // is left out, its name in `unread`.
    let mut rich = |cursor: &mut Runs<'_>, r: Range<usize>| -> Vec<rt::Span> {
        let mut out = Vec::new();
        for (sr, s) in cursor.spans(r) {
            let Some(pic) = &s.picture else {
                out.push(rich_span(&text[sr], s));
                continue;
            };
            // (A picture's run holds its pictures' characters. Anything
            // else in it, as an older build could leave it, is text.)
            let mut from = sr.start;
            for (k, _) in text[sr.clone()].match_indices(olo_kit::editor::PICTURE) {
                let at = sr.start + k;
                if at > from {
                    out.push(rich_span(&text[from..at], s));
                }
                from = at + olo_kit::editor::PICTURE.len_utf8();
                let file = &pic.path;
                match crate::pictures::export_bytes(file, false).filter(|data| crate::pictures::whole(data)) {
                    Some(data) => {
                        let picture = rt::Picture { data, width: pic.width, height: pic.height, alt: pic.alt.clone() };
                        out.push(rt::Span { picture: Some(picture), ..rich_span("", s) });
                    }
                    None if file.starts_with(crate::pictures::holding()) => {
                        let stem = file.file_stem().and_then(std::ffi::OsStr::to_str);
                        let alt = pic.alt.trim();
                        unread.push(if Some(alt) == stem { String::new() } else { olo_kit::style::one_line(alt).to_string() });
                    }
                    None => unread.push(crate::file_name(file)),
                }
            }
            if from < sr.end {
                out.push(rich_span(&text[from..sr.end], s));
            }
        }
        out
    };
    // The table being made of rows one after another.
    let mut table: Option<rt::Table> = None;
    let mut cursor = Runs::new(runs);
    for (r, p) in paragraphs(text, paras) {
        let kind = match p.kind {
            Kind::Body => rt::Kind::Body,
            Kind::Title => rt::Kind::Title,
            Kind::Heading1 => rt::Kind::Heading1,
            Kind::Heading2 => rt::Kind::Heading2,
            Kind::Heading3 => rt::Kind::Heading3,
            Kind::Quote => rt::Kind::Quote,
            Kind::Code => rt::Kind::Code,
        };
        let a = match p.align.unwrap_or(align) {
            Align::Left => rt::Align::Left,
            Align::Center => rt::Align::Center,
            Align::Right => rt::Align::Right,
            Align::Justify => rt::Align::Justify,
        };
        let list = match p.list {
            List::None => None,
            l => Some(rt::List { numbered: l == List::Number, level: p.level }),
        };
        let tabs: Vec<rt::Tab> = p
            .tabs
            .iter()
            .map(|t| rt::Tab {
                x: t.x,
                align: match t.align {
                    TabAlign::Left => rt::TabAlign::Left,
                    TabAlign::Center => rt::TabAlign::Center,
                    TabAlign::Right => rt::TabAlign::Right,
                    TabAlign::Decimal => rt::TabAlign::Decimal,
                },
            })
            .collect();
        let para = |spans: Vec<rt::Span>| rt::Paragraph {
            kind,
            list,
            indent: if list.is_none() { p.level } else { 0 },
            align: a,
            spans,
            end: None,
            table: None,
            left: p.left,
            first: p.first,
            right: p.right,
            tabs: tabs.clone(),
            picture: None,
        };
        if let Some(row) = &p.row {
            let t = table.get_or_insert_with(|| rt::Table { header: row.header, widths: row.columns.clone(), ..rt::Table::default() });
            let (mut cells_of_row, mut ends) = (Vec::new(), Vec::new());
            for c in cells(text, r) {
                // The row's paragraph settings apply to every cell. The
                // separating tab has its own formatting and link.
                cells_of_row.push(vec![para(rich(&mut cursor, c.clone()))]);
                let end = if text[c.end..].starts_with('\t') {
                    cursor.spans(c.end..c.end + 1).next().filter(|(_, s)| p.kind != Kind::Body || **s != base(Kind::Body)).map(|(_, s)| rich_span("", s))
                } else {
                    cursor.paragraph_end(c.end)
                };
                ends.push(end.unwrap_or_default());
            }
            t.rows.push(cells_of_row);
            t.ends.push(ends);
            continue;
        }
        if let Some(t) = table.take() {
            doc.paragraphs.push(rt::Paragraph { table: Some(t), ..rt::Paragraph::default() });
        }
        // A picture alone on a plain line, in the plain style and with no
        // link: a picture paragraph, placed by its alignment,
        // the form readers give such a line (`Document::tidy`).
        let plain = p.kind == Kind::Body && list.is_none() && p.level == 0 && p.left == 0.0 && p.first == 0.0 && p.right == 0.0 && tabs.is_empty();
        let mut out = rich(&mut cursor, r.clone());
        let alone = plain && out.len() == 1 && out[0].picture.is_some() && out[0].with_text("") == rich_span("", &base(Kind::Body));
        let mut paragraph = if alone { rt::Paragraph { align: a, picture: out.pop().and_then(|s| s.picture), ..rt::Paragraph::default() } } else { para(out) };
        paragraph.end = cursor.paragraph_end(r.end).map(Box::new);
        doc.paragraphs.push(paragraph);
    }
    if let Some(t) = table.take() {
        doc.paragraphs.push(rt::Paragraph { table: Some(t), ..rt::Paragraph::default() });
    }
    if unread.is_empty() { Ok(doc) } else { Err(unread) }
}

/// `text` in `s` as an `olo_richtext` span (each size said, so it looks
/// as it does here), with no picture.
fn rich_span(text: &str, s: &Style) -> olo_richtext::Span {
    olo_richtext::Span {
        text: text.to_owned(),
        exact: !text.is_empty(),
        bold: s.bold,
        italic: s.italic,
        underline: s.underline,
        strike: s.strikeout,
        size: Some(s.size),
        color: s.color,
        font: (!s.family.is_empty() && s.family != MONOSPACE).then(|| s.family.clone()),
        monospace: s.family == MONOSPACE,
        link: s.link.clone(),
        picture: None,
    }
}

/// The style a paragraph of `kind` gives its text.
fn base(kind: Kind) -> Style {
    let mut s = Style::default();
    kind.apply(&mut s);
    s
}

/// A row's cells: the bytes of `range` (a paragraph) between its tabs.
fn cells(text: &str, range: Range<usize>) -> Vec<Range<usize>> {
    olo_kit::editor::cells(&text[range.clone()]).into_iter().map(|(s, l)| range.start + s..range.start + s + l).collect()
}

/// Each paragraph's bytes (without its newline), with its setting.
fn paragraphs<'a>(text: &'a str, paras: &'a [Para]) -> impl Iterator<Item = (Range<usize>, Para)> + 'a {
    let mut at = 0;
    text.split('\n').enumerate().map(move |(i, line)| {
        let r = at..at + line.len();
        at = r.end + 1;
        (r, paras.get(i).cloned().unwrap_or_default())
    })
}

/// Exporters visit paragraphs and cells in order. Keep the run that
/// crosses a boundary for the next range.
struct Runs<'a> {
    rest: &'a [Run],
    at: usize,
}

impl<'a> Runs<'a> {
    fn new(runs: &'a [Run]) -> Self {
        Self { rest: runs, at: 0 }
    }

    /// Only a run starting at the newline needs an explicit style.
    /// At the end of the document there is no newline to write.
    fn paragraph_end(&mut self, at: usize) -> Option<olo_richtext::Span> {
        let (_, style) = self.spans(at..at + 1).next()?;
        (self.at == at).then(|| olo_richtext::Span { exact: true, ..rich_span("", style) })
    }

    fn spans(&mut self, range: Range<usize>) -> impl Iterator<Item = (Range<usize>, &'a Style)> + '_ {
        let mut next = range.start;
        std::iter::from_fn(move || {
            if next >= range.end {
                return None;
            }
            loop {
                let (run, rest) = self.rest.split_first()?;
                let end = self.at + run.len;
                if end > next {
                    let start = next;
                    next = end.min(range.end);
                    return Some((start..next, &run.style));
                }
                self.at = end;
                self.rest = rest;
            }
        })
    }
}

/// The document as Markdown: headings, lists, quotes and code blocks;
/// bold, italic, struck-out and code text; pictures as links to their
/// files (their paths as `runs` give them, a picture with none left out).
/// (Sizes, colours and fonts have no Markdown, and are left out.)
/// Numbered items keep the numbers the editor shows (`doc::list_number`).
/// With a Title in the document it is the one "#" heading and the
/// headings are a level down ("##" to "####"); with none, Heading 1 to 3
/// are "#" to "###". A Code paragraph holding a picture is written as an
/// ordinary one, its text in code spans and its pictures linked, as a
/// code block holds only text.
pub fn to_markdown(text: &str, runs: &[Run], paras: &[Para]) -> String {
    let titled = paras.iter().any(|p| p.kind == Kind::Title);
    let mut out = String::new();
    // Whether the last block written was a list item, and the fence of
    // the code block open.
    let mut last_item = false;
    let mut fence: Option<String> = None;
    let mut any = false;
    let mut in_table = false;
    // (The cells of the table being written: its widest row's.)
    let mut width = 0;
    // Each level's last number, while its list goes on (as
    // `doc::list_number` counts, in one pass).
    let mut numbers: Vec<Option<usize>> = Vec::new();
    let all: Vec<(Range<usize>, Para)> = paragraphs(text, paras).collect();
    // (A Code paragraph is a code block's line unless it holds a picture
    // or is a table's row.)
    let lines: Vec<Range<usize>> = all.iter().map(|(r, _)| r.clone()).collect();
    let pictured = pictured(text, &lines, runs);
    let mut cursor = Runs::new(runs);
    let code_line = |i: usize| all[i].1.kind == Kind::Code && all[i].1.row.is_none() && !pictured[i];
    for (i, (r, p)) in all.iter().cloned().enumerate() {
        let level = p.level as usize;
        let number = match p.list {
            List::None => {
                numbers.clear();
                0
            }
            list => {
                numbers.resize(level + 1, None);
                let n = (list == List::Number).then(|| numbers[level].map_or(1, |n| n + 1));
                numbers[level] = n;
                n.unwrap_or(0)
            }
        };
        let code = code_line(i);
        if !code && let Some(f) = fence.take() {
            out.push_str(&f);
            out.push('\n');
        }
        // A table: GitHub's, its first row the head. (The head as wide as
        // its widest row, filled out with empty cells: a reader drops a
        // cell past the head's, and fills a shorter row itself.)
        if p.row.is_some() {
            if !in_table {
                width = all[i..].iter().take_while(|(_, p)| p.row.is_some()).map(|(r, _)| cells(text, r.clone()).len()).max().unwrap_or(0);
            }
            let line = |c: &Range<usize>| inline_markdown(text, &mut cursor, c.clone(), Inline::default()).replace('|', "\\|");
            let mut row: Vec<String> = cells(text, r).iter().map(line).collect();
            if !in_table {
                row.resize(width.max(row.len()), String::new());
            }
            if !in_table && any {
                out.push('\n');
            }
            out.push_str(&format!("| {} |\n", row.join(" | ")));
            if !in_table {
                out.push_str(&format!("|{}\n", " --- |".repeat(width)));
            }
            in_table = true;
            any = true;
            last_item = false;
            continue;
        }
        in_table = false;
        if code {
            if fence.is_none() {
                if any {
                    out.push('\n');
                }
                // Longer than any run of backticks that starts one of
                // its lines, which would close it there.
                let lines = (i..all.len()).take_while(|&j| code_line(j)).map(|j| &text[all[j].0.clone()]);
                let f = "`".repeat(lines.map(fence_run).max().unwrap_or(0).max(2) + 1);
                out.push_str(&f);
                out.push('\n');
                fence = Some(f);
                any = true;
            }
            out.push_str(&text[r]);
            out.push('\n');
            last_item = false;
            continue;
        }
        if r.is_empty() && p.list == List::None {
            continue;
        }
        let item = p.list != List::None;
        let lead = match (p.kind, titled) {
            (Kind::Title, _) | (Kind::Heading1, false) => "# ",
            (Kind::Heading1, true) | (Kind::Heading2, false) => "## ",
            (Kind::Heading2, true) | (Kind::Heading3, false) => "### ",
            (Kind::Heading3, true) => "#### ",
            (Kind::Quote, _) => "> ",
            _ => "",
        };
        let heading = matches!(p.kind, Kind::Title | Kind::Heading1 | Kind::Heading2 | Kind::Heading3);
        let how = Inline { heading, quote: p.kind == Kind::Quote, line_start: lead.is_empty() && !item, code: p.kind == Kind::Code };
        let words = inline_markdown(text, &mut cursor, r, how);
        // (A paragraph that held only a picture left out is an empty one.)
        if words.is_empty() && !item {
            continue;
        }
        if any && !(item && last_item) {
            out.push('\n');
        }
        any = true;
        last_item = item;
        out.push_str(&"    ".repeat(p.level as usize));
        out.push_str(lead);
        match p.list {
            List::Bullet => out.push_str("- "),
            List::Number => out.push_str(&format!("{number}. ")),
            List::None => {}
        }
        out.push_str(&words);
        out.push('\n');
    }
    if let Some(f) = fence {
        out.push_str(&f);
        out.push('\n');
    }
    out
}

/// Which of the paragraphs `lines` (their bytes, in order) hold a
/// picture's character, in one pass over `runs`: a newline or text in a
/// picture's run is no picture. The note (`keeps`) and the writer go by
/// the same answer.
pub fn pictured(text: &str, lines: &[Range<usize>], runs: &[Run]) -> Vec<bool> {
    let mut out = vec![false; lines.len()];
    let (mut at, mut p) = (0, 0);
    for r in runs {
        let end = (at + r.len).min(text.len());
        if r.style.picture.is_some() {
            for (i, _) in text.get(at..end).unwrap_or_default().char_indices().filter(|&(_, c)| c == olo_kit::editor::PICTURE) {
                while p < lines.len() && lines[p].end <= at + i {
                    p += 1;
                }
                if let Some(holds) = out.get_mut(p) {
                    *holds = true;
                }
            }
        }
        at = end;
    }
    out
}

/// Whether `rest`, what follows an `&`, would make it a character
/// reference, which a reader turns into another character: `#` and
/// digits, `#x` and hex digits, or a name, then `;`.
fn starts_reference(rest: &str) -> bool {
    let b = rest.as_bytes();
    let (of, from): (fn(&u8) -> bool, usize) = match (b.first(), b.get(1)) {
        (Some(b'#'), Some(b'x' | b'X')) => (u8::is_ascii_hexdigit, 2),
        (Some(b'#'), _) => (u8::is_ascii_digit, 1),
        (Some(c), _) if c.is_ascii_alphabetic() => (u8::is_ascii_alphanumeric, 0),
        _ => return false,
    };
    // (The longest reference is 32 letters.)
    let n = b[from..].iter().take(33).take_while(|c| of(c)).count();
    n > 0 && b.get(from + n) == Some(&b';')
}

/// The run of backticks a code block's line starts with, after up to
/// three spaces: as long a fence there would close the block.
fn fence_run(line: &str) -> usize {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return 0;
    }
    line[spaces..].bytes().take_while(|&b| b == b'`').count()
}

/// The longest run of backticks in `s`.
fn longest_ticks(s: &str) -> usize {
    s.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// How a paragraph's text is written.
#[derive(Default, Clone, Copy)]
struct Inline {
    /// A heading's: its bold is the paragraph's, not marked.
    heading: bool,
    /// A quote's: its italics are the paragraph's.
    quote: bool,
    /// At a line's start, where a mark there would start a block.
    line_start: bool,
    /// A Code paragraph's, written as an ordinary one: all in code spans.
    code: bool,
}

/// One paragraph's text with Markdown's marks for its styles.
fn inline_markdown(text: &str, runs: &mut Runs<'_>, range: Range<usize>, how: Inline) -> String {
    let Inline { heading, quote, line_start, code: all_code } = how;
    // Spans with the same marks run together.
    type Marks<'a> = (bool, bool, bool, bool, Option<&'a str>);
    // Pictures have no marks. Their text is already Markdown.
    let mut parts: Vec<(String, Option<Marks>)> = Vec::new();
    for (r, s) in runs.spans(range) {
        let marks = (all_code || s.family == MONOSPACE, s.bold && !heading, s.italic && !quote, s.strikeout, s.link.as_deref());
        // (A picture's run holds its pictures' characters. Anything else
        // in it, as an older build could leave it, is text with the
        // run's marks.)
        let mut pieces = Vec::new();
        match &s.picture {
            None => pieces.push((r.clone(), None)),
            Some(pic) => {
                let mut from = r.start;
                for (i, c) in text[r.clone()].char_indices().filter(|&(_, c)| c == olo_kit::editor::PICTURE) {
                    let at = r.start + i;
                    pieces.push((from..at, None));
                    pieces.push((at..at + c.len_utf8(), Some(pic)));
                    from = at + c.len_utf8();
                }
                pieces.push((from..r.end, None));
            }
        }
        for (piece, pic) in pieces.into_iter().filter(|(piece, _)| !piece.is_empty()) {
            if let Some(pic) = pic {
                // (A picture with no file to link to is left out.)
                if pic.path.as_os_str().is_empty() {
                    continue;
                }
                // (Its description as text: a mark in it read as a mark
                // would be lost from it.)
                let alt = escape_markdown(&pic.alt, false);
                parts.push((format!("![{alt}]({})", link_path(&pic.path)), None));
                continue;
            }
            match parts.last_mut() {
                Some((t, Some(m))) if *m == marks => t.push_str(&text[piece]),
                _ => parts.push((text[piece].to_owned(), Some(marks))),
            }
        }
    }
    let mut out = String::new();
    for (k, (t, marks)) in parts.into_iter().enumerate() {
        let Some((code, bold, italic, strike, link)) = marks else {
            out.push_str(&t);
            continue;
        };
        // Marks hug the text: spaces at either end go outside them.
        let body = t.trim();
        let (lead, tail) = (&t[..t.len() - t.trim_start().len()], &t[t.trim_end().len()..]);
        out.push_str(lead);
        // (Spaces alone are all lead.)
        if body.is_empty() {
            continue;
        }
        if link.is_some() {
            // (A "!" just before it would make the link a picture.)
            if out.strip_suffix('!').is_some_and(|before| (before.len() - before.trim_end_matches('\\').len()) % 2 == 0) {
                out.insert(out.len() - 1, '\\');
            }
            out.push('[');
        }
        // (Code text's bold, italics and strikeout go around its span.)
        let marks = format!("{}{}{}", if strike { "~~" } else { "" }, if bold { "**" } else { "" }, if italic { "*" } else { "" });
        out.push_str(&marks);
        if code {
            // Longer than any run of backticks inside, and a space
            // inside each end where the text starts or ends with one
            // (the reader takes those spaces off again).
            let ticks = "`".repeat(longest_ticks(body) + 1);
            let pad = if body.starts_with('`') || body.ends_with('`') { " " } else { "" };
            out.push_str(&ticks);
            out.push_str(pad);
            out.push_str(body);
            out.push_str(pad);
            out.push_str(&ticks);
        } else {
            out.push_str(&escape_markdown(body, line_start && k == 0 && lead.is_empty()));
        }
        out.extend(marks.chars().rev());
        if let Some(url) = link {
            out.push_str("](");
            out.push_str(&link_url(url));
            out.push(')');
        }
        out.push_str(tail);
    }
    out
}

/// A web address as a Markdown link's destination: the characters that
/// would end it, open it in angle brackets or be read as an escape
/// written as %XX (the address means the same), its own %XX kept, and an
/// `&` that would start a character reference escaped (the reader takes
/// the backslash off).
fn link_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for (i, c) in url.char_indices() {
        match c {
            '&' if starts_reference(&url[i + 1..]) => out.push_str("\\&"),
            ' ' | '(' | ')' | '<' | '>' | '\\' => out.push_str(&format!("%{:02X}", c as u32)),
            c if c.is_control() => {
                let mut b = [0; 4];
                for byte in c.encode_utf8(&mut b).bytes() {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// A file's path as a Markdown link's destination: the characters that
/// would end it or be read as an escape written as %XX (the reader turns
/// them back: `markdown_picture`).
fn link_path(path: &std::path::Path) -> String {
    use std::fmt::Write as _;
    let path = path.as_os_str().as_encoded_bytes();
    let mut out = String::with_capacity(path.len());
    for chunk in path.utf8_chunks() {
        for c in chunk.valid().chars() {
            if c.is_control() || matches!(c, '%' | '&' | ' ' | '(' | ')' | '<' | '>' | '\\') {
                let mut b = [0; 4];
                for byte in c.encode_utf8(&mut b).bytes() {
                    let _ = write!(out, "%{byte:02X}");
                }
            } else {
                out.push(c);
            }
        }
        for byte in chunk.invalid() {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Characters Markdown would take as marks, escaped, and an `&` that
/// would start a character reference; at a line's start also those that
/// would make it a heading, quote or list.
fn escape_markdown(s: &str, line_start: bool) -> String {
    // "1." at a line's start would number a list: its dot escaped.
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    let number = (line_start && digits > 0 && s[digits..].starts_with(['.', ')'])).then_some(digits);
    let mut out = String::with_capacity(s.len());
    for (i, c) in s.char_indices() {
        let starts = line_start && i == 0;
        if matches!(c, '\\' | '*' | '_' | '`' | '[' | ']' | '<' | '~') || (c == '&' && starts_reference(&s[i + 1..])) || (starts && matches!(c, '#' | '>' | '-' | '+')) || Some(i) == number {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `data` as base64 (a picture in a web page).
fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            out.push(if k <= c.len() { ABC[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// The document as a web page: its paragraph kinds, lists, alignment and
/// every style (fonts, sizes, colours too).
pub fn to_html(text: &str, runs: &[Run], paras: &[Para], title: &str, align: Align) -> String {
    let mut cursor = Runs::new(runs);
    let mut out = format!("<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n</head>\n<body>\n", escape_html(title));
    // The lists open (numbered or not), innermost last; a quote open; code open.
    let mut lists: Vec<bool> = Vec::new();
    let mut quote = false;
    let mut code = false;
    let mut table = false;
    for (r, p) in paragraphs(text, paras) {
        if code && p.kind != Kind::Code {
            out.push_str("</code></pre>\n");
            code = false;
        }
        if table && p.row.is_none() {
            out.push_str("</table>\n");
            table = false;
        }
        let depth = if p.list == List::None { 0 } else { p.level as usize + 1 };
        while lists.len() > depth || (lists.len() == depth && depth > 0 && lists.last() != Some(&(p.list == List::Number))) {
            out.push_str(if lists.pop() == Some(true) { "</ol>\n" } else { "</ul>\n" });
        }
        if quote && p.kind != Kind::Quote {
            out.push_str("</blockquote>\n");
            quote = false;
        }
        if p.kind == Kind::Code {
            out.push_str(if code { "\n" } else { "<pre><code>" });
            code = true;
            out.push_str(&escape_html(&text[r]));
            continue;
        }
        if let Some(row) = &p.row {
            if !table {
                // Columns of widths of their own: the table across the
                // page, each its share.
                let n = cells(text, r.clone()).len();
                if row.columns.len() == n && row.columns.iter().all(|w| *w > 0.0) {
                    let total: f32 = row.columns.iter().sum();
                    out.push_str("<table style=\"border-collapse: collapse; width: 100%\">\n<colgroup>");
                    for w in &row.columns {
                        out.push_str(&format!("<col style=\"width: {:.1}%\">", w / total * 100.0));
                    }
                    out.push_str("</colgroup>\n");
                } else {
                    out.push_str("<table style=\"border-collapse: collapse\">\n");
                }
                table = true;
            }
            let tag = if row.header { "th" } else { "td" };
            out.push_str("<tr>");
            for c in cells(text, r) {
                out.push_str(&format!("<{tag} style=\"border: 1px solid #999; padding: 2px 6px\">"));
                for (r, s) in cursor.spans(c) {
                    out.push_str(&inline_html(&text[r], s, false, p.kind));
                }
                out.push_str(&format!("</{tag}>"));
            }
            out.push_str("</tr>\n");
            continue;
        }
        if p.kind == Kind::Quote && !quote {
            out.push_str("<blockquote>\n");
            quote = true;
        }
        while lists.len() < depth {
            let numbered = p.list == List::Number;
            out.push_str(if numbered { "<ol>\n" } else { "<ul>\n" });
            lists.push(numbered);
        }
        let tag = match (p.list != List::None, p.kind) {
            (true, _) => "li",
            (_, Kind::Title | Kind::Heading1) => "h1",
            (_, Kind::Heading2) => "h2",
            (_, Kind::Heading3) => "h3",
            _ => "p",
        };
        let mut css = Vec::new();
        match p.align.unwrap_or(align) {
            Align::Center => css.push("text-align: center".to_owned()),
            Align::Right => css.push("text-align: right".to_owned()),
            Align::Justify => css.push("text-align: justify".to_owned()),
            Align::Left => {}
        }
        // Indents (a list's are its own); tab stops HTML hasn't.
        if p.list == List::None {
            let left = p.level as f32 * crate::doc::INDENT + p.left;
            if left > 0.0 {
                css.push(format!("margin-left: {left}pt"));
            }
            if p.right > 0.0 {
                css.push(format!("margin-right: {}pt", p.right));
            }
            if p.first > 0.0 {
                css.push(format!("text-indent: {}pt", p.first));
            }
        }
        let style = if css.is_empty() { String::new() } else { format!(" style=\"{}\"", css.join("; ")) };
        out.push_str(&format!("<{tag}{style}>"));
        let heading = tag.starts_with('h');
        for (r, s) in cursor.spans(r.clone()) {
            out.push_str(&inline_html(&text[r], s, heading, p.kind));
        }
        if r.is_empty() {
            out.push_str("<br>");
        }
        out.push_str(&format!("</{tag}>\n"));
    }
    if code {
        out.push_str("</code></pre>\n");
    }
    if table {
        out.push_str("</table>\n");
    }
    while let Some(numbered) = lists.pop() {
        out.push_str(if numbered { "</ol>\n" } else { "</ul>\n" });
    }
    if quote {
        out.push_str("</blockquote>\n");
    }
    out.push_str("</body>\n</html>\n");
    out
}

fn inline_html(t: &str, s: &Style, heading: bool, kind: Kind) -> String {
    // A picture: the page holds it (its bytes, so the page is one file).
    if let Some(pic) = &s.picture {
        let img = crate::pictures::export_bytes(&pic.path, true).map(|data| {
            let mime = olo_richtext::kind_of_image(&data).map_or("image/png", |k| k.1);
            format!("<img src=\"data:{mime};base64,{}\" width=\"{}\" height=\"{}\" alt=\"{}\">", base64(&data), pic.width.round(), pic.height.round(), escape_html(&pic.alt))
        });
        return t.chars().filter(|&c| c == olo_kit::editor::PICTURE).map(|_| img.clone().unwrap_or_default()).collect();
    }
    let mut css = Vec::new();
    // What the paragraph's kind gives it isn't said again.
    let mut base = Style::default();
    kind.apply(&mut base);
    if !s.family.is_empty() && s.family != MONOSPACE {
        css.push(format!("font-family: '{}'", s.family.replace('\'', "")));
    }
    if s.size != base.size && !(heading && s.size == DEFAULT_SIZE) {
        css.push(format!("font-size: {}pt", s.size));
    }
    if let Some([r, g, b]) = s.color.filter(|c| s.link.is_none() || *c != LINK) {
        css.push(format!("color: #{r:02x}{g:02x}{b:02x}"));
    }
    let mut out = escape_html(t);
    if s.family == MONOSPACE && kind != Kind::Code {
        out = format!("<code>{out}</code>");
    }
    if s.underline && s.link.is_none() {
        out = format!("<u>{out}</u>");
    }
    if s.strikeout {
        out = format!("<s>{out}</s>");
    }
    if s.italic && !base.italic {
        out = format!("<em>{out}</em>");
    }
    if s.bold && !base.bold {
        out = format!("<strong>{out}</strong>");
    }
    if let Some(url) = &s.link {
        out = format!("<a href=\"{}\">{out}</a>", escape_html(url));
    }
    if !css.is_empty() {
        out = format!("<span style=\"{}\">{out}</span>", css.join("; "));
    }
    out
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {

    #[test]
    fn code_and_markdown_set_as_they_look() {
        let rust = olo_kit::code::by_name("rust").unwrap();
        let text = "fn main() {}\n// c\n";
        let (t, runs, paras) = styled_copy(text, &Source::Code(rust));
        assert_eq!(t, text);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), text.len());
        assert!(runs.iter().all(|r| r.style.family == crate::doc::MONOSPACE));
        assert!(runs.iter().filter(|r| r.style.color.is_some()).count() >= 2, "{runs:?}");
        assert_eq!(paras.len(), 3);
        let (t, _, paras) = styled_copy("# Title\n\n- one\n", &Source::Markdown(None));
        assert_eq!(t, "Title\none");
        assert_eq!(paras.len(), 2);
    }
    use super::*;
    use crate::doc::Doc;

    #[test]
    fn markdown_in() {
        let (text, runs, paras) = from_markdown("# Plan\n\nSome **bold** and `code`.\n\n- one\n- two\n  1. sub\n\n> quoted\n\n```\nfn x() {}\nlet y;\n```\n");
        assert_eq!(text, "Plan\nSome bold and code.\none\ntwo\nsub\nquoted\nfn x() {}\nlet y;");
        let kinds: Vec<(Kind, List, u8)> = paras.iter().map(|p| (p.kind, p.list, p.level)).collect();
        assert_eq!(
            kinds,
            [
                (Kind::Heading1, List::None, 0),
                (Kind::Body, List::None, 0),
                (Kind::Body, List::Bullet, 0),
                (Kind::Body, List::Bullet, 0),
                (Kind::Body, List::Number, 1),
                (Kind::Quote, List::None, 0),
                (Kind::Code, List::None, 0),
                (Kind::Code, List::None, 0),
            ]
        );
        let d = Doc::with_paras(text, Some(runs), Some(paras));
        assert!(d.style_at(d.text().find("bold").unwrap() + 1).bold);
        assert_eq!(d.style_at(d.text().find("code").unwrap() + 1).family, MONOSPACE);
        assert_eq!(d.paras().len(), 8);
    }

    #[test]
    fn markdown_round_trip() {
        let md = "# Plan\n\nSome **bold** and *italic* and `code`, [a link](https://example.com/a).\n\n- one\n- two\n    1. sub\n\n> quoted\n\n```\nfn x() {}\n```\n";
        let (text, runs, paras) = from_markdown(md);
        assert_eq!(to_markdown(&text, &runs, &paras), md);
    }

    #[test]
    fn markdown_escapes() {
        let (text, runs, paras) = from_markdown("1\\. not a list and a \\*star\\*\n");
        assert_eq!(text, "1. not a list and a *star*");
        assert_eq!(to_markdown(&text, &runs, &paras), "1\\. not a list and a \\*star\\*\n");
    }

    /// Text that Markdown would read as its marks comes back from the
    /// reader as it was written: a fence in a code block, backticks in
    /// code, a link whose address has a parenthesis, and a space between
    /// two bold words (written once).
    #[test]
    fn markdown_written_reads_back_as_it_was() {
        let text = "```\n  ````x\nUse `a`` here\nA B\nsee it";
        let mono = Style { family: MONOSPACE.into(), ..Style::default() };
        let bold = Style { bold: true, ..Style::default() };
        let link = Style { link: Some("https://e.com/a(b c".into()), ..Style::default() };
        let run = |len, style: &Style| Run { len, style: style.clone() };
        let plain = Style::default();
        let runs = [run(12, &plain), run(4, &plain), run(4, &mono), run(6, &plain), run(1, &bold), run(1, &plain), run(1, &bold), run(1, &plain), run(6, &link)];
        let code = Para { kind: Kind::Code, ..Para::default() };
        let paras = [code.clone(), code, Para::default(), Para::default(), Para::default()];
        let md = to_markdown(text, &runs, &paras);
        let (back, back_runs, back_paras) = from_markdown(&md);
        assert_eq!(back, text, "{md}");
        assert_eq!(back_paras.iter().map(|p| p.kind).collect::<Vec<_>>(), [Kind::Code, Kind::Code, Kind::Body, Kind::Body, Kind::Body], "{md}");
        let d = Doc::with_paras(back, Some(back_runs), Some(back_paras));
        let at = |s: &str| d.text().find(s).unwrap();
        assert_eq!(d.style_at(at("`a``") + 1).family, MONOSPACE, "{md}");
        assert!(d.style_at(at("A B") + 1).bold && d.style_at(at("A B") + 3).bold, "{md}");
        assert_eq!(d.style_at(at("see it") + 1).link.as_deref(), Some("https://e.com/a%28b%20c"), "{md}");
    }

    /// What would read back as other text comes back as it was written:
    /// an `&` that starts a character reference, in text, in a picture's
    /// description and in a link's address, and in a picture's file name,
    /// which leads to that file and not to one named as the reference
    /// reads. A table's row set to Code is a row, after a code block, and
    /// code in bold in a link, in a Code paragraph with a picture, reads
    /// back bold and linked. Before, each read back as another character,
    /// the second picture was read, the row went inside the code block,
    /// and the code lost its bold and link.
    #[test]
    fn markdown_reads_back_references_rows_and_marked_code_as_written() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let printer = concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png");
        let named = dir.path().join(std::ffi::OsStr::from_bytes(b"a&amp;b\xe9.png"));
        let plain = dir.path().join(std::ffi::OsStr::from_bytes(b"a&b\xe9.png"));
        std::fs::copy(printer, &named).unwrap();
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        std::fs::write(&plain, other.into_inner()).unwrap();
        let picture = crate::doc::Picture { path: named.clone(), width: 48.0, height: 48.0, alt: "Figure &copy;".into() };
        let run = |len, style: Style| Run { len, style };
        let link = Style { link: Some("https://example.org/?q=&amp;".into()), ..Style::default() };
        let text = "&amp; \u{FFFC} see";
        let runs = [run(6, Style::default()), run(3, Style { picture: Some(picture), ..Style::default() }), run(1, Style::default()), run(3, link)];
        let md = to_markdown(text, &runs, &[Para::default()]);
        let (back, back_runs, _) = from_markdown_in(&md, Some(dir.path()));
        assert_eq!(back, text, "{md}");
        let d = Doc::with_paras(back, Some(back_runs), None);
        let pic = d.style_at(7).picture.clone().expect("no picture read back");
        assert_eq!((std::path::Path::new(&pic.path), pic.alt.as_str()), (named.as_path(), "Figure &copy;"), "{md}");
        assert_eq!(d.style_at(d.text().find("see").unwrap() + 1).link.as_deref(), Some("https://example.org/?q=&amp;"), "{md}");
        // A Code row after a code line.
        let code = Para { kind: Kind::Code, ..Para::default() };
        let row = Para { row: Some(Row::default()), ..code.clone() };
        let md = to_markdown("x = 1\na\tb", &[run(9, Style::default())], &[code.clone(), row]);
        let (_, _, paras) = from_markdown(&md);
        assert!(paras.len() == 2 && paras[0].kind == Kind::Code && paras[1].row.is_some(), "{md}");
        // Code in bold in a link, in a Code paragraph with a picture.
        let marked = Style { bold: true, link: Some("https://e.com/".into()), ..Style::default() };
        let picture = crate::doc::Picture { path: "/nowhere.png".into(), width: 48.0, height: 48.0, alt: String::new() };
        let md = to_markdown("word \u{FFFC}", &[run(4, marked), run(1, Style::default()), run(3, Style { picture: Some(picture), ..Style::default() })], &[code]);
        let (back, back_runs, _) = from_markdown(&md);
        let s = Doc::with_paras(back, Some(back_runs), None).style_at(1);
        assert_eq!((s.family.as_str(), s.bold, s.link.as_deref()), (MONOSPACE, true, Some("https://e.com/")), "{md}");
    }

    /// Markdown writes what it was given and reads it back so (code
    /// review's findings 7, 9, 10 and 11 on FIX 3, the first three as
    /// Export had them before): a "!" just before a link, a letter typed
    /// in bold beside a picture, a run an older build left holding a
    /// picture and text, every cell of a table whose rows differ in
    /// length, and a link after a picture in the second of two Code
    /// paragraphs that one picture run spans, which the note says nothing
    /// about. Before, the link was written as a picture and lost with the
    /// "!", the letters were left out, the third cell was dropped, and
    /// the note said the link would be lost though it was written.
    #[test]
    fn markdown_writes_text_beside_pictures_links_and_cells_as_they_are() {
        let run = |len, style: Style| Run { len, style };
        let link = Style { link: Some("https://example.org".into()), ..Style::default() };
        let md = to_markdown("Go!site", &[run(3, Style::default()), run(4, link.clone())], &[Para::default()]);
        assert_eq!(md, "Go\\![site](https://example.org)\n");
        let (back, back_runs, _) = from_markdown(&md);
        let d = Doc::with_paras(back, Some(back_runs), None);
        assert_eq!((d.text(), d.style_at(4).link.as_deref()), ("Go!site", Some("https://example.org")), "{md}");
        // Bold typed after a picture, nothing selected.
        let picture = crate::doc::Picture { path: "/nowhere.png".into(), width: 48.0, height: 48.0, alt: "Chart".into() };
        let mut d = Doc::with_paras(String::new(), None, None);
        d.insert_picture(0..0, picture.clone(), 0..0);
        let at = d.text().len();
        d.restyle(at..at, at..at, |s| s.bold = true);
        d.edit(at..at, "X", at..at);
        // (The letter isn't part of the picture: a picture's run holds
        // only its picture.)
        assert!(d.style_at(at + 1).picture.is_none());
        let bold_after = |text: &str, runs: &[Run]| {
            let md = to_markdown(text, runs, &[Para::default()]);
            let (back, back_runs, _) = from_markdown(&md);
            let d = Doc::with_paras(back, Some(back_runs), None);
            let x = d.text().find('X').unwrap_or_else(|| panic!("X lost: {md}"));
            assert!(md.starts_with("![Chart](/nowhere.png)") && d.style_at(x + 1).bold, "{md}");
        };
        bold_after(d.text(), d.runs());
        // (One run, picture and letter, as an older build kept them.)
        let mixed = Style { bold: true, picture: Some(picture.clone()), ..Style::default() };
        bold_after("\u{FFFC}X", &[run(4, mixed)]);
        // A table's rows of two cells, three and one: the head as wide as
        // the widest, the others as they are.
        let row = Para { row: Some(Row::default()), ..Para::default() };
        let md = to_markdown("A\tB\n1\t2\t3\nx", &[run(11, Style::default())], &[row.clone(), row.clone(), row]);
        assert_eq!(md, "| A | B |  |\n| --- | --- | --- |\n| 1 | 2 | 3 |\n| x |\n");
        let (back, _, _) = from_markdown(&md);
        assert_eq!(back.lines().nth(1), Some("1\t2\t3"), "{md}");
        // One picture run over two Code paragraphs, a link after.
        let code = Para { kind: Kind::Code, ..Para::default() };
        let text = "\u{FFFC}\n\u{FFFC} see";
        let runs = [run(7, Style { picture: Some(picture), ..Style::default() }), run(4, link)];
        let lost = crate::keeps::keeps(1, text, &runs, &[code.clone(), code.clone()], Align::Left, None).markdown;
        assert!(!lost.contains(&crate::keeps::Lost::CodeStyles), "{lost:?}");
        let md = to_markdown(text, &runs, &[code.clone(), code]);
        let (back, back_runs, _) = from_markdown(&md);
        let d = Doc::with_paras(back, Some(back_runs), None);
        let see = d.text().find("see").unwrap_or_else(|| panic!("{md}"));
        assert_eq!(d.style_at(see + 1).link.as_deref(), Some("https://example.org"), "{md}");
    }

    /// Saved as Markdown, numbered items keep the numbers the window
    /// shows (each written "1." before), and under a Title the headings
    /// go a level down, the Title the one "#" (Heading 1 was written as
    /// another "#").
    #[test]
    fn markdown_keeps_numbers_and_puts_headings_under_a_title() {
        let mut d = Doc::new("Trip\nDay one\na\nb\nsub\nc\nAfter".into(), None);
        d.set_kind(0..0, 0..0, Kind::Title);
        d.set_kind(5..5, 0..0, Kind::Heading1);
        d.set_paras(13..22, 0..0, |p| p.list = List::Number);
        d.set_paras(17..18, 0..0, |p| p.level = 1);
        assert_eq!(to_markdown(d.text(), d.runs(), d.paras()), "# Trip\n\n## Day one\n\n1. a\n2. b\n    1. sub\n3. c\n\nAfter\n");
    }

    #[test]
    fn word_and_opendocument_round_trip() {
        let (text, runs, paras) = from_markdown("# Plan\n\nSome **bold**, *italic*, `code` and [a link](https://e.com).\n\n- one\n    1. sub\n\n> quoted\n");
        for write in [olo_richtext::write_docx, olo_richtext::write_odt] {
            let bytes = write(&to_rich(&text, &runs, &paras, Align::Left)).unwrap();
            let read = if bytes.starts_with(b"PK") && bytes.windows(8).any(|w| w == b"mimetype") { olo_richtext::read_odt(&bytes) } else { olo_richtext::read_docx(&bytes) };
            let (t2, r2, p2) = from_rich(read.unwrap()).unwrap();
            assert_eq!(t2, text);
            assert_eq!(p2, paras);
            assert_eq!(Doc::with_paras(t2, Some(r2), None).runs(), Doc::with_paras(text.clone(), Some(runs.clone()), None).runs());
        }
    }

    #[test]
    fn html_out() {
        let (text, runs, paras) = from_markdown("# T\n\n- a\n    - b\n\nend **x**\n");
        let html = to_html(&text, &runs, &paras, "T & co", Align::Left);
        assert!(html.contains("<title>T &amp; co</title>"));
        assert!(html.contains("<h1>T</h1>\n<ul>\n<li>a</li>\n<ul>\n<li>b</li>\n</ul>\n</ul>\n<p>end <strong>x</strong></p>"), "{html}");
    }

    #[test]
    fn tables_in_and_out() {
        let (text, runs, paras) = from_markdown("| Name | Size |\n|---|--:|\n| a | 1 |\n\nAfter\n");
        assert_eq!(text, "Name\tSize\na\t1\nAfter");
        assert!(paras[0].row.as_ref().is_some_and(|r| r.header) && paras[1].row.as_ref().is_some_and(|r| !r.header) && paras[2].row.is_none());
        let md = to_markdown(&text, &runs, &paras);
        assert!(md.starts_with("| **Name** | **Size** |\n| --- | --- |\n| a | 1 |\n\nAfter"), "{md}");
        let rich = to_rich(&text, &runs, &paras, Align::Left);
        let t = rich.paragraphs[0].table.as_ref().expect("a table");
        assert!(t.header && t.rows.len() == 2 && olo_richtext::Table::cell_text(&t.rows[1][1]) == "1");
        // And back: rows again.
        let (text2, _, paras2) = from_rich(rich).unwrap();
        assert_eq!(text2, text);
        assert!(paras2[0].row.as_ref().is_some_and(|r| r.header));
        // Columns dragged wider keep their widths, through Word too.
        let mut paras3 = paras.clone();
        for p in paras3.iter_mut().filter_map(|p| p.row.as_mut()) {
            p.columns = vec![0.75, 0.25];
        }
        let docx = olo_richtext::write_docx(&to_rich(&text, &runs, &paras3, Align::Left)).unwrap();
        let (_, _, paras4) = from_rich(olo_richtext::read_docx(&docx).unwrap()).unwrap();
        assert_eq!(paras4[1].row.as_ref().map(|r| r.columns.clone()), Some(vec![0.75, 0.25]));
        let html = to_html(&text, &runs, &paras, "t", Align::Left);
        assert!(html.contains("<table") && html.contains("<th") && html.contains("<td"));

        // A tab with a style of its own is still text inside the first cell.
        let mut rich = to_rich(&text, &runs, &paras, Align::Left);
        rich.paragraphs[0].table.as_mut().unwrap().rows[1][0][0].spans.push(olo_richtext::Span { text: "\t".into(), italic: true, ..Default::default() });
        let (text, runs, paras) = from_rich(rich).unwrap();
        assert_eq!(text, "Name\tSize\na \t1\nAfter");
        let again = to_rich(&text, &runs, &paras, Align::Left);
        assert_eq!(again.paragraphs[0].table.as_ref().unwrap().rows[1].len(), 2);
    }

    #[test]
    fn ruler_settings_in_and_out() {
        // A paragraph's indents and tab stops, through each format.
        let text = "Ruled\t1\t2.5";
        let para = Para { left: 18.0, first: 36.0, right: 9.0, tabs: vec![Tab { x: 144.0, align: TabAlign::Right }, Tab { x: 216.0, align: TabAlign::Decimal }], ..Para::default() };
        let runs = vec![Run { len: text.len(), style: Style::default() }];
        let rich = to_rich(text, &runs, std::slice::from_ref(&para), Align::Left);
        for bytes in [olo_richtext::write_docx(&rich).unwrap(), olo_richtext::write_odt(&rich).unwrap(), olo_richtext::write_rtf(&rich).unwrap()] {
            let back = olo_richtext::read_docx(&bytes).or_else(|_| olo_richtext::read_odt(&bytes)).or_else(|_| olo_richtext::read_rtf(&bytes)).unwrap();
            let (_, _, paras) = from_rich(back).unwrap();
            assert_eq!((paras[0].left, paras[0].first, paras[0].right), (18.0, 36.0, 9.0));
            assert_eq!(paras[0].tabs, para.tabs);
        }
    }

    /// A document with a picture between two lines of text.
    fn with_picture() -> (String, Vec<Run>, Vec<Para>, String) {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png").to_owned();
        let pic = crate::doc::Picture { path: file.clone().into(), width: 48.0, height: 48.0, alt: "A printer".into() };
        let text = "Above\n\u{FFFC}\nBelow".to_owned();
        let runs = vec![Run { len: 6, style: Style::default() }, Run { len: 3, style: Style { picture: Some(pic), ..Style::default() } }, Run { len: 6, style: Style::default() }];
        let paras = vec![Para::default(), Para { align: Some(Align::Center), ..Para::default() }, Para::default()];
        (text, runs, paras, file)
    }

    #[test]
    fn a_named_monospace_font_and_the_default_one_stay_distinct() {
        let runs = ["Fira Code", MONOSPACE].map(|family| Run { len: 1, style: Style { family: family.into(), ..Style::default() } });
        let doc = to_rich("ab", &runs, &[Para::default()], Align::Left);
        for (name, bytes) in [("file.rtf", olo_richtext::write_rtf(&doc)), ("file.docx", olo_richtext::write_docx(&doc)), ("file.odt", olo_richtext::write_odt(&doc))] {
            let back = olo_richtext::read_bytes(std::path::Path::new(name), &bytes.unwrap()).unwrap();
            assert_eq!(from_rich(back).unwrap().1, runs, "{name}");
        }
    }

    #[test]
    fn rich_text_keeps_the_style_of_each_paragraph_break() {
        let row = Row { columns: vec![0.5, 0.5], header: false };
        for (first, row) in [("A", None), ("A\tB", Some(row))] {
            let text = format!("{first}\n\nB");
            let runs = [
                Run { len: first.len(), style: Style { bold: true, ..Style::default() } },
                Run { len: 1, style: Style::default() },
                Run { len: 1, style: Style { size: 24.0, ..Style::default() } },
                Run { len: 1, style: Style::default() },
            ];
            let rich = to_rich(&text, &runs, &[Para { row, ..Para::default() }], Align::Left);
            let rtf = olo_richtext::write_rtf(&rich).unwrap();
            let (back, styles, _) = from_own_rich(olo_richtext::read_rtf(&rtf).unwrap()).unwrap();
            assert_eq!(back, text);
            assert_eq!(styles, runs);
        }
    }

    #[test]
    fn rich_text_keeps_style_overrides_and_the_table_rows_layout_and_links() {
        let heading = base(Kind::Heading1);
        let no_bold = Style { bold: false, ..heading.clone() };
        let link = Style { link: Some("https://example.org/item".into()), underline: false, ..heading.clone() };
        let quote = Style { italic: false, ..base(Kind::Quote) };
        let code = Style { family: "Georgia".into(), ..base(Kind::Code) };
        let text = "A\tB\nC\nD";
        // Paragraph breaks take the preceding character's style.
        let runs = [Run { len: 1, style: no_bold }, Run { len: 3, style: link }, Run { len: 2, style: quote }, Run { len: 1, style: code }];
        let paras = [
            Para { kind: Kind::Heading1, level: 2, align: Some(Align::Right), row: Some(Row { columns: vec![0.25, 0.75], header: true }), ..Para::default() },
            Para { kind: Kind::Quote, ..Para::default() },
            Para { kind: Kind::Code, ..Para::default() },
        ];
        let rtf = olo_richtext::write_rtf(&to_rich(text, &runs, &paras, Align::Left)).unwrap();
        let (back, styles, layout) = from_own_rich(olo_richtext::read_rtf(&rtf).unwrap()).unwrap();
        assert_eq!(back, text);
        assert_eq!(layout, paras);
        assert_eq!(styles, runs);
    }

    /// A table row in a heading's look keeps that look in the tab
    /// between its cells, read back from Rich Text.
    #[test]
    fn a_heading_rows_tab_keeps_its_look_in_rich_text() {
        let heading = base(Kind::Heading1);
        let text = "Name\tSize";
        let runs = [Run { len: text.len(), style: heading.clone() }];
        let paras = [Para { kind: Kind::Heading1, row: Some(Row { columns: vec![0.5, 0.5], header: false }), ..Para::default() }];
        let rtf = olo_richtext::write_rtf(&to_rich(text, &runs, &paras, Align::Left)).unwrap();
        let (back, runs, _) = from_rich(olo_richtext::read_rtf(&rtf).unwrap()).unwrap();
        assert_eq!(back, text);
        let doc = Doc::with_paras(back, Some(runs), None);
        let at = |i: usize| {
            doc.runs()
                .iter()
                .scan(0, |end, r| {
                    *end += r.len;
                    Some((*end, r.style.clone()))
                })
                .find(|(end, _)| *end > i)
                .map(|(_, s)| s)
        };
        assert_eq!(at(0).as_ref().map(|s| (s.bold, s.size)), Some((true, 22.0)), "the cell’s text lost its look");
        assert_eq!(at(4), at(0), "the tab between the cells came back in another look");
    }

    #[test]
    fn pictures_in_every_format() {
        if let Some(dir) = crate::pictures::tests::own_cache("convert::tests::pictures_in_every_format") {
            assert_eq!(crate::pictures::tests::held_in(&dir), 1, "the picture read back kept in its own cache");
            return;
        }
        let (text, runs, paras, file) = with_picture();
        // Word and the others: a picture paragraph, centred, its bytes.
        let rich = to_rich(&text, &runs, &paras, Align::Left);
        assert_eq!(rich.paragraphs.len(), 3);
        let pic = rich.paragraphs[1].picture.as_ref().expect("a picture");
        assert_eq!((pic.width, pic.height, rich.paragraphs[1].align), (48.0, 48.0, olo_richtext::Align::Center));
        assert_eq!(pic.data, std::fs::read(&file).unwrap());
        // A linked picture alone on a line keeps its link.
        let url = "https://example.com/printer";
        let linked = Style { underline: true, color: Some(LINK), link: Some(url.into()), picture: runs[1].style.picture.clone(), ..Style::default() };
        let beside = to_rich("\u{FFFC}", &[Run { len: 3, style: linked }], &[Para::default()], Align::Left);
        assert!(beside.paragraphs[0].picture.is_none(), "a linked picture became a paragraph of its own");
        let kept: Vec<_> = beside.paragraphs[0].spans.iter().filter(|s| s.picture.is_some()).map(|s| s.link.as_deref()).collect();
        assert_eq!(kept, [Some(url)], "the linked picture or its link left out");
        // Back: its character, the picture its style (a file of its own).
        let docx = olo_richtext::write_docx(&rich).unwrap();
        let (t2, r2, p2) = from_rich(olo_richtext::read_docx(&docx).unwrap()).unwrap();
        assert_eq!(t2, text);
        let back = r2.iter().find_map(|r| r.style.picture.clone()).expect("a picture");
        assert_eq!((back.width, back.height, back.alt.as_str()), (48.0, 48.0, "A printer"));
        assert_eq!(std::fs::read(&back.path).unwrap(), std::fs::read(&file).unwrap());
        assert_eq!(p2[1].align, Some(Align::Center));
        // A web page holds it; Markdown points at it, and reads it back.
        let html = to_html(&text, &runs, &paras, "t", Align::Left);
        assert!(html.contains("<img src=\"data:image/png;base64,iVBOR") && html.contains("alt=\"A printer\""), "{html}");
        let md = to_markdown(&text, &runs, &paras);
        assert!(md.contains(&format!("![A printer]({file})")), "{md}");
        let (t3, r3, _) = from_markdown_in(&md, None);
        assert!(t3.contains('\u{FFFC}'));
        assert!(r3.iter().any(|r| r.style.picture.as_ref().is_some_and(|p| p.path == std::path::Path::new(&file) && p.width == 12.0)));
        // Its description whole, marks and all.
        let alt = "A [big] *printer* `x` \\ _y_";
        let mut runs = runs;
        runs[1].style.picture.as_mut().unwrap().alt = alt.into();
        let md = to_markdown(&text, &runs, &paras);
        let (_, r4, _) = from_markdown_in(&md, None);
        assert_eq!(r4.iter().find_map(|r| r.style.picture.as_ref()).map(|p| p.alt.as_str()), Some(alt), "{md}");
    }
}

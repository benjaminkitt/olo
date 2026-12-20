//! Rich Text Format (.rtf). Read as a stream of groups and control
//! words: the font and colour tables, the style sheet's names for the
//! paragraph kinds, lists from the list table (or Word 95's `\pn`),
//! links from fields, tables flattened to a paragraph a row (cells
//! apart by tabs), text in any Windows code page or as `\u`; pictures,
//! headers, footers, notes and whatever a reader may ignore (`\*`) left
//! out. Written as Word and LibreOffice read it: a style sheet and a
//! list table, and each paragraph's formatting spelled out, since an RTF
//! reader takes a paragraph's look from its own words, not its style.
//! A file this writes carries a mark right after its first line: the
//! digest of its other bytes ([`check_mark`]).

use std::{collections::HashMap, fmt::Write as _};

use sha2::{Digest as _, Sha256};

use crate::{Align, Document, Kind, List, Paragraph, Picture, Span, Tab, TabAlign, Table, xml::is_mono};

/// Twips (twentieths of a point) in half an inch: an indent level.
const LEVEL: i32 = 720;
/// The font code is set in.
const MONO: &str = "Courier New";
/// Twips across a page's text (US Letter less inch margins): a table's
/// width, shared out between its columns.
const TEXT_WIDTH: i32 = 9360;
/// The colour links are drawn in (Word's).
const LINK_BLUE: [u8; 3] = [0x05, 0x63, 0xC1];
/// RTF's `\levelnfc` for a bullet, and for no number at all.
const NFC_BULLET: i32 = 23;
const NFC_NONE: i32 = 255;

/// What every file the writer makes begins with; the mark is the very
/// next thing.
const HEADER: &str = "{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1\n";
/// The mark: an ignorable group of fixed length, its version, then the
/// digest in 64 lowercase hex digits, then its line's end.
const MARK_START: &str = "{\\*\\olomark";
const MARK_VERSION: &str = "1";
const MARK_END: &str = "}\n";
const MARK_LEN: usize = MARK_START.len() + MARK_VERSION.len() + 1 + 64 + MARK_END.len();
/// What the digest begins with: its purpose and the mark's version.
const MARK_TAG: &[u8] = b"olo-richtext rtf mark 1\0";
/// The largest file [`check_mark`] looks at.
pub const MARK_LIMIT: usize = 256 << 20;
/// How many bytes the check reads between asking whether to stop.
const STOP_EVERY: usize = 1 << 20;

/// The style sheet: each kind's style number is its place here.
const KINDS: [(Kind, &str); 7] =
    [(Kind::Body, "Normal"), (Kind::Heading1, "heading 1"), (Kind::Heading2, "heading 2"), (Kind::Heading3, "heading 3"), (Kind::Title, "Title"), (Kind::Quote, "Quote"), (Kind::Code, "Source Code")];

/// How a kind of paragraph looks (sizes in points, spacing in twips),
/// as the DOCX writer's styles have it: what the writer spells out on
/// each paragraph and the reader takes off again.
struct Look {
    size: f32,
    bold: bool,
    italic: bool,
    mono: bool,
    before: u32,
    after: u32,
}

fn look(kind: Kind) -> Look {
    let l = |size, bold, italic, mono, before, after| Look { size, bold, italic, mono, before, after };
    match kind {
        Kind::Body => l(12.0, false, false, false, 0, 0),
        Kind::Title => l(28.0, true, false, false, 120, 200),
        Kind::Heading1 => l(22.0, true, false, false, 280, 80),
        Kind::Heading2 => l(18.0, true, false, false, 240, 80),
        Kind::Heading3 => l(14.0, true, false, false, 200, 80),
        Kind::Quote => l(12.0, false, true, false, 80, 80),
        Kind::Code => l(12.0, false, false, true, 0, 0),
    }
}

// ---- writing ----

/// Text as RTF: ASCII as it is (`\`, `{` and `}` escaped), the rest as
/// `\u` with a `?` for readers without Unicode.
fn text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut units = [0u16; 2];
    for c in s.chars() {
        match c {
            '\\' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            '\t' => out.push_str("\\tab "),
            '\n' => out.push_str("\\line "),
            c if (c as u32) < 0x20 => {}
            c if (c as u32) < 0x80 => out.push(c),
            c => {
                for u in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{}?", *u as i16);
                }
            }
        }
    }
    out
}

/// A list's definition: bullets, or numbers counting from 1 at each
/// level.
fn list_def(id: u32, bullet: bool) -> String {
    let mut s = format!("{{\\list\\listtemplateid{id}\\listhybrid");
    for l in 0..9 {
        let (nfc, level_text, numbers) = if bullet { (NFC_BULLET, format!("\\'01{}", ["\\u8226?", "\\u9702?", "\\u9642?"][l % 3]), "") } else { (0, format!("\\'02\\'0{l}."), "\\'01") };
        let indent = LEVEL * (l as i32 + 1);
        let _ = write!(
            s,
            "{{\\listlevel\\levelnfc{nfc}\\levelnfcn{nfc}\\leveljc0\\leveljcn0\\levelfollow0\\levelstartat1\\levelspace0\\levelindent0\
             {{\\leveltext\\leveltemplateid{}{level_text};}}{{\\levelnumbers{numbers};}}\\fi-360\\li{indent}\\lin{indent}}}",
            id * 10 + l as u32
        );
    }
    let _ = write!(s, "{{\\listname ;}}\\listid{id}}}");
    s
}

/// What a kind's text looks like, spelled out (after `\plain`).
fn char_look(kind: Kind) -> String {
    let lk = look(kind);
    let mut s = format!("\\f{}\\fs{}", if lk.mono { 1 } else { 0 }, (lk.size * 2.0) as i32);
    if lk.bold {
        s.push_str("\\b");
    }
    if lk.italic {
        s.push_str("\\i");
    }
    s
}

/// What a kind's paragraphs look like (spacing, a quotation's indents).
fn para_look(kind: Kind) -> String {
    let lk = look(kind);
    let mut s = String::new();
    if lk.before > 0 {
        let _ = write!(s, "\\sb{}", lk.before);
    }
    if lk.after > 0 {
        let _ = write!(s, "\\sa{}", lk.after);
    }
    if kind == Kind::Heading1 || kind == Kind::Heading2 || kind == Kind::Heading3 {
        let level = match kind {
            Kind::Heading1 => 0,
            Kind::Heading2 => 1,
            _ => 2,
        };
        let _ = write!(s, "\\keepn\\outlinelevel{level}");
    }
    s
}

/// The fonts and colours the body uses, numbered as it goes.
struct Tables {
    fonts: Vec<String>,
    colors: Vec<[u8; 3]>,
}

impl Tables {
    fn font(&mut self, name: &str) -> usize {
        self.fonts.iter().position(|f| f == name).unwrap_or_else(|| {
            self.fonts.push(name.to_owned());
            self.fonts.len() - 1
        })
    }

    /// Its number in the colour table (0 is "auto").
    fn color(&mut self, c: [u8; 3]) -> usize {
        1 + self.colors.iter().position(|x| *x == c).unwrap_or_else(|| {
            self.colors.push(c);
            self.colors.len() - 1
        })
    }
}

pub fn write(doc: &Document) -> Result<Vec<u8>, String> {
    let mut t = Tables { fonts: vec![doc.font.clone().unwrap_or_else(|| "Times New Roman".into()), MONO.into()], colors: vec![LINK_BLUE] };
    // Each numbered list counts from 1: a list of its own.
    let mut numbered_lists = 0u32;
    let mut in_numbered = false;
    // Where each level of the current numbered list is (for readers
    // that show `\listtext` rather than number lists themselves).
    let mut counts = [0u32; 9];
    let mut body = String::new();
    for p in &doc.paragraphs {
        let numbered = p.list.is_some_and(|l| l.numbered);
        if numbered && !in_numbered {
            numbered_lists += 1;
            counts = [0; 9];
        }
        if p.list.is_none() {
            in_numbered = false;
        } else if numbered {
            in_numbered = true;
        }
        match &p.table {
            Some(table) => write_table(&mut body, table, numbered_lists, &mut counts, &mut t),
            None => paragraph(&mut body, p, numbered_lists, &mut counts, &mut t, Place::Flow),
        }
    }
    // The mark's digest is filled in last, over everything else.
    let mut out = format!("{HEADER}{MARK_START}{MARK_VERSION} {:064}{MARK_END}{{\\fonttbl", 0);
    for (i, f) in t.fonts.iter().enumerate() {
        let family = if i == 1 || is_mono(f) { "\\fmodern" } else { "\\fnil" };
        let _ = write!(out, "{{\\f{i}{family}\\fcharset0 {};}}", text(f));
    }
    out.push_str("}\n{\\colortbl;");
    for [r, g, b] in &t.colors {
        let _ = write!(out, "\\red{r}\\green{g}\\blue{b};");
    }
    out.push_str("}\n{\\stylesheet");
    for (i, (kind, name)) in KINDS.iter().enumerate() {
        let based = if i == 0 { String::new() } else { "\\sbasedon0\\snext0".into() };
        let indent = if *kind == Kind::Quote { "\\li720\\ri720" } else { "" };
        let _ = write!(out, "{{\\s{i}{}{indent}{}{based} {name};}}", para_look(*kind), char_look(*kind));
    }
    out.push_str("}\n{\\*\\listtable");
    out.push_str(&list_def(1, true));
    for k in 1..=numbered_lists {
        out.push_str(&list_def(k + 1, false));
    }
    out.push_str("}\n{\\*\\listoverridetable");
    for id in 1..=numbered_lists + 1 {
        let _ = write!(out, "{{\\listoverride\\listid{id}\\listoverridecount0\\ls{id}}}");
    }
    out.push_str("}\n\\margl1440\\margr1440\\margt1440\\margb1440\\viewkind4\n");
    // The page's header and footer: one paragraph each, its parts a tab
    // apart at a centre and a right stop, the page's number and count as
    // PAGE and NUMPAGES fields. Set on purpose with nothing in them,
    // they are written empty, so a reader knows the pages have no
    // number.
    let empty = |parts: &[String; 3]| parts.iter().all(String::is_empty);
    for (word, parts) in [("header", &doc.header), ("footer", &doc.footer)] {
        if empty(parts) && !(doc.page_set && empty(&doc.header) && empty(&doc.footer)) {
            continue;
        }
        let _ = write!(out, "{{\\{word}\\pard\\plain\\tqc\\tx{}\\tqr\\tx{TEXT_WIDTH} ", TEXT_WIDTH / 2);
        for (k, part) in parts.iter().enumerate() {
            if k > 0 {
                out.push_str("\\tab ");
            }
            for bit in crate::bits(part) {
                match bit {
                    crate::Bit::Text(t) => out.push_str(&text(t)),
                    crate::Bit::Page => out.push_str("{\\field{\\*\\fldinst PAGE}{\\fldrslt 1}}"),
                    crate::Bit::Pages => out.push_str("{\\field{\\*\\fldinst NUMPAGES}{\\fldrslt 1}}"),
                }
            }
        }
        out.push_str("\\par}\n");
    }
    out.push_str(&body);
    out.push_str("}\n");
    let mut bytes = out.into_bytes();
    let hex_at = HEADER.len() + MARK_START.len() + MARK_VERSION.len() + 1;
    let digest = mark_digest(&bytes, &|| false).expect("never stopped");
    bytes[hex_at..hex_at + 64].copy_from_slice(&digest);
    Ok(bytes)
}

/// The mark's digest of a file the writer made, in lowercase hex:
/// SHA-256 over its tag, every byte before the mark and every byte after
/// it. `Err` when `stop` says to.
fn mark_digest(bytes: &[u8], stop: &dyn Fn() -> bool) -> Result<[u8; 64], Unmarked> {
    let mut hash = Sha256::new();
    hash.update(MARK_TAG);
    for part in [&bytes[..HEADER.len()], &bytes[HEADER.len() + MARK_LEN..]] {
        for chunk in part.chunks(STOP_EVERY) {
            if stop() {
                return Err(Unmarked::Stopped);
            }
            hash.update(chunk);
        }
    }
    let mut hex = [0u8; 64];
    for (k, b) in hash.finalize().iter().enumerate() {
        hex[2 * k] = b"0123456789abcdef"[(b >> 4) as usize];
        hex[2 * k + 1] = b"0123456789abcdef"[(b & 15) as usize];
    }
    Ok(hex)
}

/// Points in twentieths (twips).
fn twips(points: f32) -> i32 {
    (points.max(0.0) * 20.0).round() as i32
}

/// A table, ruled: each row's cells defined (their right edges), then
/// their paragraphs, in the table (`\intbl`), each cell's last ended by
/// `\cell`, and the row by `\row`.
fn write_table(out: &mut String, table: &Table, numbered_list: u32, counts: &mut [u32; 9], t: &mut Tables) {
    let edges = table.edges(TEXT_WIDTH as u32);
    for (r, row) in table.rows.iter().enumerate() {
        out.push_str("\\trowd\\trgaph108\\trleft0");
        if r == 0 && table.header {
            out.push_str("\\trhdr");
        }
        for edge in &edges {
            let _ = write!(out, "\\clbrdrt\\brdrs\\brdrw10\\clbrdrl\\brdrs\\brdrw10\\clbrdrb\\brdrs\\brdrw10\\clbrdrr\\brdrs\\brdrw10\\cellx{edge}");
        }
        out.push('\n');
        let plain = Span::default();
        for c in 0..edges.len() {
            let end = table.ends.get(r).and_then(|ends| ends.get(c)).unwrap_or(&plain);
            match row.get(c).filter(|cell| !cell.is_empty()) {
                Some(cell) => {
                    for (k, p) in cell.iter().enumerate() {
                        paragraph(out, p, numbered_list, counts, t, if k + 1 == cell.len() { Place::EndsCell(end) } else { Place::InCell });
                    }
                }
                None => {
                    out.push_str("\\pard\\plain\\intbl");
                    cell_end(out, end, Kind::Body, t);
                }
            }
        }
        out.push_str("\\row\n");
    }
}

/// Where a paragraph is: in the flow, in a table's cell, or the last of
/// its cell, which ends the cell (in that end's formatting).
#[derive(Clone, Copy)]
enum Place<'a> {
    Flow,
    InCell,
    EndsCell(&'a Span),
}

/// A paragraph, ended by `\par`; the last of a cell's ends the cell
/// instead.
fn paragraph(out: &mut String, p: &Paragraph, numbered_list: u32, counts: &mut [u32; 9], t: &mut Tables, place: Place) {
    let style = KINDS.iter().position(|(k, _)| *k == p.kind).unwrap_or(0);
    let _ = write!(out, "\\pard\\plain{}\\s{style}{}", if matches!(place, Place::Flow) { "" } else { "\\intbl" }, para_look(p.kind));
    let mut marker = None;
    match p.list {
        Some(l) => {
            let level = l.level.min(8) as usize;
            let ls = if l.numbered { numbered_list + 1 } else { 1 };
            let _ = write!(out, "\\ls{ls}\\ilvl{level}\\li{}\\fi-360", LEVEL * (level as i32 + 1));
            marker = Some(if l.numbered {
                counts[level] += 1;
                counts[level + 1..].iter_mut().for_each(|c| *c = 0);
                format!("{}.", counts[level])
            } else {
                ["\u{2022}", "\u{25E6}", "\u{25AA}"][level % 3].to_owned()
            });
        }
        None => {
            let quote = p.kind == Kind::Quote;
            let left = p.indent as i32 * LEVEL + if quote { LEVEL } else { 0 } + twips(p.left);
            if left > 0 {
                let _ = write!(out, "\\li{left}");
            }
            let right = if quote { LEVEL } else { 0 } + twips(p.right);
            if right > 0 {
                let _ = write!(out, "\\ri{right}");
            }
            if p.first > 0.0 {
                let _ = write!(out, "\\fi{}", twips(p.first));
            }
        }
    }
    for tab in &p.tabs {
        let kind = match tab.align {
            TabAlign::Left => "",
            TabAlign::Center => "\\tqc",
            TabAlign::Right => "\\tqr",
            TabAlign::Decimal => "\\tqdec",
        };
        let _ = write!(out, "{kind}\\tx{}", twips(tab.x));
    }
    match p.align {
        Align::Left => {}
        Align::Center => out.push_str("\\qc"),
        Align::Right => out.push_str("\\qr"),
        Align::Justify => out.push_str("\\qj"),
    }
    out.push_str(&char_look(p.kind));
    if let Some(m) = marker {
        let _ = write!(out, "{{\\listtext\\pard\\plain{} {}\\tab}}", char_look(Kind::Body), text(&m));
    }
    if let Some(pic) = &p.picture {
        picture(out, pic);
    }
    let mut i = 0;
    while i < p.spans.len() {
        match &p.spans[i].link {
            Some(url) => {
                // (A quotation mark would end the field's argument.)
                let _ = write!(out, "{{\\field{{\\*\\fldinst{{HYPERLINK \"{}\"}}}}{{\\fldrslt", text(&url.replace('"', "%22")));
                while i < p.spans.len() && p.spans[i].link.as_ref() == Some(url) {
                    run(out, &p.spans[i], true, p.kind, t);
                    i += 1;
                }
                out.push_str("}}");
            }
            None => {
                run(out, &p.spans[i], false, p.kind, t);
                i += 1;
            }
        }
    }
    match place {
        Place::EndsCell(end) => cell_end(out, end, p.kind, t),
        _ => out.push_str("\\par\n"),
    }
}

/// Whether a cell's end or a picture, in a paragraph of `kind`, is
/// written with formatting of its own: in a group that starts again from
/// `\plain`, so every reader gives it that formatting and this one reads
/// it back exactly. It is when it has any, or in code, whose look a
/// reader would take as its own; else it is in the kind's look, which
/// the reader takes off.
fn own_look(s: &Span, kind: Kind) -> bool {
    !s.plain() || look(kind).mono
}

/// A cell's end, in its last paragraph's kind: `\cell`, in the kind's
/// look or one of its own ([`own_look`]).
fn cell_end(out: &mut String, end: &Span, kind: Kind, t: &mut Tables) {
    if own_look(end, kind) {
        let _ = writeln!(out, "{{\\plain{} \\cell}}", words(end, false, t));
    } else {
        out.push_str("\\cell\n");
    }
}

/// A PNG or JPEG as `\\pict`, its bytes in hex, as big as it is on the
/// page; other kinds of picture RTF readers don't take are left out.
fn picture(out: &mut String, pic: &Picture) {
    let blip = match pic.kind() {
        Some(("png", _)) => "\\pngblip",
        Some(("jpeg", _)) => "\\jpegblip",
        _ => return,
    };
    let (w, h) = crate::pixels(&pic.data).unwrap_or((0, 0));
    let _ = write!(out, "{{\\*\\shppict{{\\pict{blip}\\picw{w}\\pich{h}\\picwgoal{}\\pichgoal{}", twips(pic.width), twips(pic.height));
    // Its description, as Word writes it: a shape property of the picture.
    if !pic.alt.is_empty() {
        let _ = write!(out, "{{\\*\\picprop{{\\sp{{\\sn wzDescription}}{{\\sv {}}}}}}}", text(&pic.alt));
    }
    for (k, b) in pic.data.iter().enumerate() {
        if k % 64 == 0 {
            out.push('\n');
        }
        let _ = write!(out, "{b:02x}");
    }
    out.push_str("}}");
}

/// A span: its formatting's words in a group, then its text or its
/// picture. A picture's formatting is its own ([`own_look`]), and a link's
/// look is its text's, not a picture's.
fn run(out: &mut String, s: &Span, link: bool, kind: Kind, t: &mut Tables) {
    let own = s.picture.is_some() && own_look(s, kind);
    let words = words(s, link && s.picture.is_none(), t);
    out.push('{');
    if own {
        out.push_str("\\plain");
    }
    if own || !words.is_empty() {
        out.push_str(&words);
        out.push(' ');
    }
    match &s.picture {
        Some(pic) => picture(out, pic),
        None => out.push_str(&text(&s.text)),
    }
    out.push('}');
}

/// A span's formatting as words (a link's look added), after the
/// paragraph's `\plain` and its kind's look.
fn words(s: &Span, link: bool, t: &mut Tables) -> String {
    let mut words = String::new();
    if let Some(f) = &s.font {
        let _ = write!(words, "\\f{}", t.font(f));
    } else if s.monospace {
        words.push_str("\\f1");
    }
    if s.bold {
        words.push_str("\\b");
    }
    if s.italic {
        words.push_str("\\i");
    }
    if s.underline || link {
        words.push_str("\\ul");
    }
    if s.strike {
        words.push_str("\\strike");
    }
    if let Some(size) = s.size {
        let _ = write!(words, "\\fs{}", (size * 2.0).round() as i32);
    }
    if let Some(c) = s.color.or(link.then_some(LINK_BLUE)) {
        let _ = write!(words, "\\cf{}", t.color(c));
    }
    words
}

// ---- reading ----

/// What a group's text is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Dest {
    Text,
    /// Left out: pictures, headers, notes, `\*` destinations not known.
    Skip,
    Fonts,
    Colors,
    Styles,
    Lists,
    Overrides,
    /// A field's instruction (a link's address, a page number).
    FieldInst,
    /// The page's header (0) or footer (1).
    Page(usize),
    /// A picture's description and data (`\\pict`).
    Pict,
    /// A picture's properties (`\\*\\picprop`), a property's name
    /// (`\\sn`) and its value (`\\sv`).
    PicProp,
    PropName,
    PropValue,
    /// Word 95's list numbering for the paragraph.
    Numbering,
}

/// What holds within a group (each `{` starts with a copy of it).
#[derive(Debug, Clone)]
struct State {
    dest: Dest,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    hidden: bool,
    /// Half-points.
    size: i32,
    font: i32,
    color: usize,
    link: Option<String>,
    /// How many characters stand in for each `\u` (to skip).
    uc: i32,
    style: i32,
    /// Twips.
    left: i32,
    align: Align,
    ls: i32,
    ilvl: i32,
    numbering: Option<List>,
    outline: Option<i32>,
    /// The paragraph is in a table.
    intbl: bool,
    /// Twips: the first line's indent, the right one.
    first: i32,
    right: i32,
    /// Tab stops so far, and how the next lines text up.
    tabs: Vec<Tab>,
    tab_align: TabAlign,
    /// The character formatting is a cell end's or a picture's own (a
    /// `\plain` in a group opened inside the paragraph), and whether a
    /// size and a font were set since.
    own: bool,
    size_set: bool,
    font_set: bool,
    /// How deep in groups the paragraph's `\pard` was (none yet: any
    /// depth is less). It ends with the group it was in.
    pard_depth: usize,
}

impl State {
    fn new() -> State {
        State {
            dest: Dest::Text,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            hidden: false,
            size: 24,
            font: 0,
            color: 0,
            link: None,
            uc: 1,
            style: 0,
            left: 0,
            align: Align::Left,
            ls: 0,
            ilvl: 0,
            numbering: None,
            outline: None,
            intbl: false,
            first: 0,
            right: 0,
            tabs: Vec::new(),
            tab_align: TabAlign::Left,
            own: false,
            size_set: false,
            font_set: false,
            pard_depth: usize::MAX,
        }
    }

    fn plain(&mut self, deff: i32, own: bool) {
        (self.bold, self.italic, self.underline, self.strike, self.hidden) = (false, false, false, false, false);
        (self.size, self.font, self.color) = (24, deff, 0);
        (self.own, self.size_set, self.font_set) = (own, false, false);
    }

    fn pard(&mut self) {
        (self.style, self.left, self.align, self.ls, self.ilvl, self.numbering, self.outline, self.intbl) = (0, 0, Align::Left, 0, 0, None, None, false);
        (self.first, self.right, self.tab_align) = (0, 0, TabAlign::Left);
        self.tabs.clear();
    }
}

/// The encoding of a Windows code page (or a Mac one, 10000).
fn encoding(cp: u16) -> &'static encoding_rs::Encoding {
    let label = match cp {
        932 => "shift_jis".to_owned(),
        936 => "gbk".into(),
        949 => "euc-kr".into(),
        950 => "big5".into(),
        10000 => "macintosh".into(),
        437 | 850 => "ibm866".into(),
        cp => format!("windows-{cp}"),
    };
    encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::WINDOWS_1252)
}

/// The code page a font's `\fcharset` means (None: the document's).
fn charset_page(charset: i32) -> Option<u16> {
    Some(match charset {
        77 => 10000,
        128 => 932,
        129 => 949,
        134 => 936,
        136 => 950,
        161 => 1253,
        162 => 1254,
        163 => 1258,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        204 => 1251,
        222 => 874,
        238 => 1250,
        _ => return None,
    })
}

struct Reader {
    st: State,
    stack: Vec<State>,
    deff: i32,
    page: u16,
    /// Fonts by number: name and code page (if its own).
    fonts: HashMap<i32, (String, Option<u16>)>,
    font_now: (i32, String, Option<u16>),
    colors: Vec<Option<[u8; 3]>>,
    color_now: [Option<u8>; 3],
    /// Paragraph styles' names by number.
    styles: HashMap<i32, String>,
    style_now: (i32, String, bool),
    /// Lists by id: each level's number format.
    lists: HashMap<i32, Vec<i32>>,
    list_now: Option<(i32, Vec<i32>)>,
    /// `\ls` numbers to list ids.
    overrides: HashMap<i32, i32>,
    override_id: i32,
    numbering_now: Option<List>,
    field: String,
    /// Bytes in the code page, waiting to be decoded together.
    bytes: Vec<u8>,
    /// Characters still to skip after a `\u`.
    skip: i32,
    high: Option<u16>,
    ignorable: bool,
    spans: Vec<Span>,
    paragraphs: Vec<Paragraph>,
    /// The table being read, its row, the row's cell, and the row's
    /// cells' ends.
    table: Option<Table>,
    row: Vec<Vec<Paragraph>>,
    cell: Vec<Paragraph>,
    row_ends: Vec<Span>,
    /// The page's header's and footer's text (`Dest::Page`).
    margins: [Option<String>; 2],
    /// The picture being read (`Dest::Pict`).
    pict: Option<Pict>,
    /// The spans of the paragraph whose formatting is their own (pictures
    /// written with it, [`own_look`]), by place: no look comes off them.
    own_spans: Vec<usize>,
    /// The picture property being read: its name and value.
    prop: (String, String),
    /// The row being defined repeats at the top of each page.
    row_header: bool,
    /// Its cells' right edges (twips).
    row_edges: Vec<i32>,
}

/// A `\\pict` being read: its type, its data's bytes (a hex digit
/// waiting for its pair), its size in pixels, as wanted (twips) and its
/// scale (percent).
#[derive(Default)]
struct Pict {
    kind: Option<&'static str>,
    data: Vec<u8>,
    nibble: Option<u8>,
    px: (i32, i32),
    goal: (i32, i32),
    scale: (i32, i32),
    /// Its description (`wzDescription`).
    alt: String,
}

/// What [`read`] says of bytes that aren't RTF.
pub const NOT_RTF: &str = "This isn't an RTF document.";

pub fn read(bytes: &[u8]) -> Result<Document, String> {
    if !bytes.starts_with(b"{\\rtf") {
        return Err(NOT_RTF.into());
    }
    let mut r = Reader {
        st: State::new(),
        stack: Vec::new(),
        deff: 0,
        page: 1252,
        fonts: HashMap::new(),
        font_now: (0, String::new(), None),
        colors: Vec::new(),
        color_now: [None; 3],
        styles: HashMap::new(),
        style_now: (0, String::new(), true),
        lists: HashMap::new(),
        list_now: None,
        overrides: HashMap::new(),
        override_id: 0,
        numbering_now: None,
        field: String::new(),
        bytes: Vec::new(),
        skip: 0,
        high: None,
        ignorable: false,
        spans: Vec::new(),
        paragraphs: Vec::new(),
        table: None,
        row: Vec::new(),
        cell: Vec::new(),
        row_ends: Vec::new(),
        margins: [None, None],
        pict: None,
        own_spans: Vec::new(),
        prop: (String::new(), String::new()),
        row_header: false,
        row_edges: Vec::new(),
    };
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        match b {
            b'{' => {
                r.flush();
                r.skip = 0;
                r.stack.push(r.st.clone());
            }
            b'}' => {
                r.flush();
                r.skip = 0;
                let Some(outer) = r.stack.pop() else { break };
                let inner = std::mem::replace(&mut r.st, outer);
                if inner.dest != r.st.dest {
                    r.ended(inner.dest);
                }
                if r.stack.is_empty() {
                    break;
                }
            }
            b'\\' => {
                let Some(&c) = bytes.get(i) else { break };
                if c.is_ascii_alphabetic() {
                    let Some((word, param, next)) = control_word(bytes, i, |_| true) else { break };
                    i = next;
                    let word = std::str::from_utf8(word).unwrap_or("");
                    if word == "bin" {
                        // Binary data: its bytes, unread.
                        r.flush();
                        i += param.unwrap_or(0).max(0) as usize;
                        continue;
                    }
                    if r.skip > 0 {
                        r.skip -= 1;
                        continue;
                    }
                    r.flush();
                    r.word(word, param);
                } else if c == b'\'' {
                    let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
                    i += 3;
                    if r.skip > 0 {
                        r.skip -= 1;
                        continue;
                    }
                    if let Some(v) = hex {
                        r.bytes.push(v);
                    }
                } else {
                    i += 1;
                    if r.skip > 0 {
                        r.skip -= 1;
                        continue;
                    }
                    r.flush();
                    match c {
                        b'\\' | b'{' | b'}' => r.char(c as char),
                        b'~' => r.char('\u{a0}'),
                        b'_' => r.char('\u{2011}'),
                        b'*' => r.ignorable = true,
                        b'\r' | b'\n' => r.word("par", None),
                        _ => {}
                    }
                }
            }
            b'\r' | b'\n' => {}
            _ => {
                if r.skip > 0 {
                    r.skip -= 1;
                } else if b < 0x80 {
                    r.flush();
                    r.char(b as char);
                } else {
                    r.bytes.push(b);
                }
            }
        }
    }
    r.flush();
    if !r.spans.is_empty() {
        r.end_paragraph();
    }
    if !r.cell.is_empty() || !r.row.is_empty() {
        r.end_row();
    }
    r.end_table();
    let font = r.fonts.get(&r.deff).map(|(n, _)| n.clone()).filter(|n| !n.is_empty());
    let mut doc = Document { paragraphs: r.paragraphs, font, ..Document::default() };
    for (k, text) in r.margins.iter().enumerate() {
        if let Some(text) = text {
            doc.page_set = true;
            let parts = crate::parts(text, Align::Left);
            if k == 0 {
                doc.header = parts;
            } else {
                doc.footer = parts;
            }
        }
    }
    doc.tidy();
    Ok(doc)
}

/// The control word whose letters begin at `i`: its word, its number
/// (as `i64` parses it, none when it overflows, then held to `i32`), and
/// where what follows it begins (past the space that ends it). `go_on` is
/// asked at each of its bytes, and `None` comes back when it says no.
fn control_word(bytes: &[u8], mut i: usize, mut go_on: impl FnMut(usize) -> bool) -> Option<(&[u8], Option<i32>, usize)> {
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        if !go_on(i) {
            return None;
        }
        i += 1;
    }
    let word = &bytes[start..i];
    let negative = i < bytes.len() && bytes[i] == b'-';
    if negative {
        i += 1;
    }
    let (mut value, mut digits) = (Some(0i64), false);
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        if !go_on(i) {
            return None;
        }
        let d = i64::from(bytes[i] - b'0');
        value = value.and_then(|v| v.checked_mul(10)).and_then(|v| if negative { v.checked_sub(d) } else { v.checked_add(d) });
        digits = true;
        i += 1;
    }
    let param = value.filter(|_| digits).map(|v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
    if i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    Some((word, param, i))
}

/// Why a file's mark doesn't stand: [`check_mark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmarked {
    /// No mark where the writer puts it: another program's file, or one
    /// written before there was a mark.
    Absent,
    /// A mark of a version this build doesn't know.
    Version(u32),
    /// The mark is not as the writer writes it, or the bytes around it
    /// are not the ones it was made over.
    Changed,
    /// The mark's control word in another place.
    Elsewhere,
    /// A second mark.
    Twice,
    /// Larger than the check reads ([`MARK_LIMIT`]).
    TooLarge,
    /// Stopped (`stop`) before the check finished.
    Stopped,
}

/// Whether `bytes` carry a mark of a version this build knows, in the
/// one place the writer puts it, after exactly the first line it
/// writes, with the mark's control word nowhere else, and are the bytes
/// the mark's digest was made over. It says nothing of who wrote the
/// file: anyone can make a digest. `stop` is asked before each mebibyte
/// read, and the check ends with [`Unmarked::Stopped`] when it says to.
pub fn check_mark(bytes: &[u8], stop: &dyn Fn() -> bool) -> Result<(), Unmarked> {
    if bytes.len() > MARK_LIMIT {
        return Err(Unmarked::TooLarge);
    }
    let at = HEADER.len();
    let here = bytes.get(at..).is_some_and(|b| b.starts_with(MARK_START.as_bytes()));
    if here {
        // Its version: a later one's mark is read by its own rules. (A
        // `u32` has ten digits at most, so eleven are enough to look at.)
        let rest = &bytes[at + MARK_START.len()..];
        let digits = &rest[..rest.iter().take(11).take_while(|b| b.is_ascii_digit()).count()];
        if digits != MARK_VERSION.as_bytes() {
            let version = std::str::from_utf8(digits).ok().and_then(|d| d.parse::<u32>().ok()).filter(|v| v.to_string().as_bytes() == digits);
            return Err(version.map_or(Unmarked::Changed, Unmarked::Version));
        }
        // After exactly the writer's first line (the mark's word in its
        // place is a second mark).
        if bytes[..at] != *HEADER.as_bytes() {
            return Err(if mark_word(&bytes[..at], stop)? { Unmarked::Twice } else { Unmarked::Changed });
        }
        // Then one space, 64 lowercase hex digits and the line's end,
        // exactly.
        let shape = rest
            .get(digits.len()..digits.len() + 1 + 64 + MARK_END.len())
            .is_some_and(|m| m[0] == b' ' && m[1..65].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) && m[65..] == *MARK_END.as_bytes());
        if !shape {
            return Err(Unmarked::Changed);
        }
    }
    if mark_word(&bytes[if here { at + MARK_LEN } else { 0 }..], stop)? {
        return Err(if here { Unmarked::Twice } else { Unmarked::Elsewhere });
    }
    if !here {
        return Err(Unmarked::Absent);
    }
    let hex_at = at + MARK_START.len() + MARK_VERSION.len() + 1;
    if mark_digest(bytes, stop)? != bytes[hex_at..hex_at + 64] {
        return Err(Unmarked::Changed);
    }
    Ok(())
}

/// Whether the mark's control word is in `bytes`, read as the reader
/// reads them: `\\`, `\{` and `\}` are characters, `\'hh` a byte, and
/// `\binN`'s N bytes data.
fn mark_word(bytes: &[u8], stop: &dyn Fn() -> bool) -> Result<bool, Unmarked> {
    let word = MARK_START.trim_start_matches("{\\*\\").as_bytes();
    // (Asked at the first byte read and at the first of each mebibyte
    // after, inside a word or its number too.)
    let mut next = 0;
    let mut go_on = |i: usize| {
        if i < next {
            return true;
        }
        next = (i / STOP_EVERY + 1) * STOP_EVERY;
        !stop()
    };
    let mut i = 0;
    while i < bytes.len() {
        if !go_on(i) {
            return Err(Unmarked::Stopped);
        }
        let b = bytes[i];
        i += 1;
        if b != b'\\' {
            continue;
        }
        match bytes.get(i) {
            Some(c) if c.is_ascii_alphabetic() => {
                let (w, param, after) = control_word(bytes, i, &mut go_on).ok_or(Unmarked::Stopped)?;
                if w == word {
                    return Ok(true);
                }
                i = if w == b"bin" { after.saturating_add(param.unwrap_or(0).max(0) as usize) } else { after };
            }
            Some(b'\'') => i += 3,
            Some(_) => i += 1,
            None => {}
        }
    }
    Ok(false)
}

impl Reader {
    /// A word in a font's, a style's or a link's name: `\uN` (and `\ucN`)
    /// as in the text, so a name beyond ASCII is read as it was written.
    fn names_word(&mut self, word: &str, n: i32) {
        match word {
            "u" => {
                if let Some(c) = self.unicode(n) {
                    self.char(c);
                }
            }
            "uc" => self.st.uc = n.max(0),
            _ => {}
        }
    }

    /// `\uN`: the character, once both halves of a pair outside the
    /// Basic Multilingual Plane have come (None for the first half).
    /// The fallback characters after it are skipped (`\ucN`).
    fn unicode(&mut self, n: i32) -> Option<char> {
        let unit = (if n < 0 { n + 0x10000 } else { n }) as u16;
        self.skip = self.st.uc;
        match (self.high.take(), unit) {
            (_, 0xD800..=0xDBFF) => {
                self.high = Some(unit);
                None
            }
            (Some(h), 0xDC00..=0xDFFF) => char::decode_utf16([h, unit]).next().and_then(Result::ok),
            (_, u) => char::from_u32(u as u32),
        }
    }

    /// Decode the code page's bytes waiting (in the font's code page, if
    /// it has one).
    fn flush(&mut self) {
        if self.bytes.is_empty() {
            return;
        }
        let page = self.fonts.get(&self.st.font).and_then(|(_, p)| *p).unwrap_or(self.page);
        let bytes = std::mem::take(&mut self.bytes);
        let (s, _, _) = encoding(page).decode(&bytes);
        for c in s.chars() {
            self.char(c);
        }
    }

    /// A character of the current destination.
    fn char(&mut self, c: char) {
        match self.st.dest {
            Dest::Text => self.text(c),
            Dest::Fonts => {
                if c == ';' {
                    let (n, name, page) = std::mem::take(&mut self.font_now);
                    self.fonts.insert(n, (name.trim().to_owned(), page));
                } else {
                    self.font_now.1.push(c);
                }
            }
            Dest::Colors => {
                if c == ';' {
                    let [r, g, b] = std::mem::take(&mut self.color_now);
                    let any = r.is_some() || g.is_some() || b.is_some();
                    self.colors.push(any.then(|| [r.unwrap_or(0), g.unwrap_or(0), b.unwrap_or(0)]));
                }
            }
            Dest::Styles => {
                if c == ';' {
                    let (n, name, para) = std::mem::replace(&mut self.style_now, (0, String::new(), true));
                    if para {
                        self.styles.insert(n, name.trim().to_owned());
                    }
                } else {
                    self.style_now.1.push(c);
                }
            }
            Dest::FieldInst => self.field.push(c),
            Dest::Page(k) => {
                if let Some(t) = &mut self.margins[k] {
                    t.push(c);
                }
            }
            Dest::PropName => self.prop.0.push(c),
            Dest::PropValue => self.prop.1.push(c),
            Dest::Pict => {
                if let (Some(p), Some(v)) = (&mut self.pict, c.to_digit(16)) {
                    match p.nibble.take() {
                        Some(hi) => p.data.push(hi << 4 | v as u8),
                        None => p.nibble = Some(v as u8),
                    }
                }
            }
            _ => {}
        }
    }

    /// A character of the document's text, in the style that holds.
    fn text(&mut self, c: char) {
        if self.st.hidden {
            return;
        }
        let st = &self.st;
        let (font, monospace, color, size) = formatting(st, &self.fonts, self.deff, &self.colors);
        if let Some(last) = self.spans.last_mut()
            && last.picture.is_none()
            && (last.bold, last.italic, last.underline, last.strike, last.size, last.color, last.font.as_deref(), last.monospace, last.link.as_ref())
                == (st.bold, st.italic, st.underline, st.strike, size, color, font, monospace, st.link.as_ref())
        {
            last.text.push(c);
            return;
        }
        let span = Span { text: c.to_string(), ..self.styled() };
        self.spans.push(span);
    }

    /// A span's formatting as its own, after a `\plain` in its group: a
    /// size only as set, and a font only as set (the document's too; a
    /// monospaced one's name as `monospace`, as text's is).
    fn own_formatting(&self, mut s: Span) -> Span {
        if !self.st.size_set {
            s.size = None;
        }
        if self.st.font_set
            && let Some((name, _)) = self.fonts.get(&self.st.font)
        {
            (s.font, s.monospace) = if is_mono(name) { (None, true) } else { (Some(name.clone()), false) };
        }
        s
    }

    /// The character formatting that holds, as a span with no text.
    fn styled(&self) -> Span {
        let st = &self.st;
        let (font, monospace, color, size) = formatting(st, &self.fonts, self.deff, &self.colors);
        Span {
            text: String::new(),
            bold: st.bold,
            italic: st.italic,
            underline: st.underline,
            strike: st.strike,
            size,
            color,
            font: font.map(str::to_owned),
            monospace,
            link: st.link.clone(),
            picture: None,
        }
    }

    /// A destination's group closed.
    fn ended(&mut self, dest: Dest) {
        match dest {
            // A picture's description.
            Dest::PropValue => {
                if self.prop.0.trim() == "wzDescription"
                    && let Some(p) = &mut self.pict
                {
                    p.alt = std::mem::take(&mut self.prop.1);
                }
            }
            Dest::Lists => {
                if let Some((id, levels)) = self.list_now.take() {
                    self.lists.insert(id, levels);
                }
            }
            Dest::FieldInst => {
                // HYPERLINK "address" (switches aside; `\l` is a place in
                // the document, not a link out).
                let inst = std::mem::take(&mut self.field);
                // In a header or footer, the page's number or count.
                if let Dest::Page(k) = self.st.dest
                    && let Some(t) = &mut self.margins[k]
                {
                    match inst.split_whitespace().next().map(str::to_ascii_uppercase).as_deref() {
                        Some("PAGE") => t.push_str("{page}"),
                        Some("NUMPAGES" | "SECTIONPAGES") => t.push_str("{pages}"),
                        _ => {}
                    }
                }
                let mut words = inst.split_whitespace();
                if words.next().is_some_and(|w| w.eq_ignore_ascii_case("HYPERLINK")) && !inst.contains("\\l ") {
                    let url = match (inst.find('"'), inst.rfind('"')) {
                        (Some(a), Some(b)) if b > a => inst[a + 1..b].to_owned(),
                        _ => words.find(|w| !w.starts_with('\\')).unwrap_or("").to_owned(),
                    };
                    if !url.is_empty() {
                        self.st.link = Some(url);
                    }
                }
            }
            Dest::Numbering => self.st.numbering = self.numbering_now.take(),
            Dest::Pict => {
                // A PNG or JPEG: in the text where it is, in the
                // formatting that holds there, as big as it wants to be
                // (else its pixels at 96 per inch). Alone in its
                // paragraph, it is placed as the paragraph is.
                let Some(p) = self.pict.take() else { return };
                let Some(_) = p.kind.filter(|_| !p.data.is_empty()) else { return };
                let size = |goal: i32, px: i32, scale: i32| {
                    let pt = if goal > 0 { goal as f32 / 20.0 } else { px.max(1) as f32 * 0.75 };
                    pt * if scale > 0 { scale as f32 / 100.0 } else { 1.0 }
                };
                let picture = Picture { width: size(p.goal.0, p.px.0, p.scale.0), height: size(p.goal.1, p.px.1, p.scale.1), data: p.data, alt: p.alt };
                let span = Span { picture: Some(picture), ..self.styled() };
                if self.st.own {
                    self.own_spans.push(self.spans.len());
                    self.spans.push(self.own_formatting(span));
                } else {
                    self.spans.push(span);
                }
            }
            _ => {}
        }
    }

    fn word(&mut self, word: &str, param: Option<i32>) {
        let ignorable = std::mem::take(&mut self.ignorable);
        let n = param.unwrap_or(0);
        let on = param != Some(0);
        let dest = self.st.dest;
        // Destinations, known and not.
        match word {
            "fonttbl" => return self.st.dest = Dest::Fonts,
            "colortbl" => return self.st.dest = Dest::Colors,
            "stylesheet" => return self.st.dest = Dest::Styles,
            "listtable" => return self.st.dest = Dest::Lists,
            "listoverridetable" => return self.st.dest = Dest::Overrides,
            "fldinst" => {
                self.field.clear();
                return self.st.dest = Dest::FieldInst;
            }
            // (In a header, the field's own words stand for it.)
            "fldrslt" => return self.st.dest = if matches!(dest, Dest::Skip | Dest::Page(_)) { Dest::Skip } else { Dest::Text },
            // The header and footer of every page (or the right-hand ones).
            "header" | "headerr" | "footer" | "footerr" => {
                let k = usize::from(word.starts_with("footer"));
                self.margins[k] = Some(String::new());
                return self.st.dest = Dest::Page(k);
            }
            "pn" => {
                self.numbering_now = Some(List { numbered: true, level: 0 });
                return self.st.dest = Dest::Numbering;
            }
            // The Unicode text of `\upr`'s pair (the other is skipped).
            "ud" => return self.st.dest = Dest::Text,
            // A picture (Word's own: `\*\shppict` around it; the
            // `\nonshppict` beside it is for older readers).
            "pict" if dest == Dest::Text => {
                self.pict = Some(Pict { scale: (100, 100), ..Pict::default() });
                return self.st.dest = Dest::Pict;
            }
            "shppict" => return,
            "picprop" if dest == Dest::Pict => return self.st.dest = Dest::PicProp,
            "sn" if dest == Dest::PicProp => {
                self.prop.0.clear();
                return self.st.dest = Dest::PropName;
            }
            "sv" if dest == Dest::PicProp => {
                self.prop.1.clear();
                return self.st.dest = Dest::PropValue;
            }
            "upr" => return self.st.dest = Dest::Skip,
            "info" | "pict" | "headerl" | "headerf" | "footerl" | "footerf" | "footnote" | "object" | "xe" | "tc" | "txe" | "rxe" | "annotation" | "atnid" | "atnauthor" | "listtext" | "pntext"
            | "nonshppict" | "shp" | "template" | "revtbl" | "filetbl" | "comment" | "doccomm" => return self.st.dest = Dest::Skip,
            _ if ignorable && !matches!(dest, Dest::Lists | Dest::Overrides) => return self.st.dest = Dest::Skip,
            _ => {}
        }
        match dest {
            Dest::Skip | Dest::PicProp => {}
            // A link's address: its characters beyond ASCII as `\u`, as
            // the writer's `text` puts them.
            Dest::FieldInst => self.names_word(word, n),
            // A property's text: its characters, tabs and breaks as the
            // writer's `text` puts them.
            Dest::PropName | Dest::PropValue => {
                let c = match word {
                    "tab" => Some('\t'),
                    "line" => Some('\n'),
                    "u" => self.unicode(n),
                    "uc" => {
                        self.st.uc = n.max(0);
                        None
                    }
                    _ => None,
                };
                if let Some(c) = c {
                    self.char(c);
                }
            }
            Dest::Pict => {
                if let Some(p) = &mut self.pict {
                    match word {
                        "pngblip" => p.kind = Some("png"),
                        "jpegblip" => p.kind = Some("jpeg"),
                        "picw" => p.px.0 = n,
                        "pich" => p.px.1 = n,
                        "picwgoal" => p.goal.0 = n,
                        "pichgoal" => p.goal.1 = n,
                        "picscalex" => p.scale.0 = n,
                        "picscaley" => p.scale.1 = n,
                        _ => {}
                    }
                }
            }
            // A header's or footer's text: its tabs, breaks and characters.
            Dest::Page(k) => {
                let c = match word {
                    "tab" => Some('\t'),
                    "par" | "line" => Some(' '),
                    "emdash" => Some('\u{2014}'),
                    "endash" => Some('\u{2013}'),
                    "bullet" => Some('\u{2022}'),
                    "lquote" => Some('\u{2018}'),
                    "rquote" => Some('\u{2019}'),
                    "ldblquote" => Some('\u{201C}'),
                    "rdblquote" => Some('\u{201D}'),
                    "u" => self.unicode(n),
                    "uc" => {
                        self.st.uc = n.max(0);
                        None
                    }
                    _ => None,
                };
                if let (Some(c), Some(t)) = (c, &mut self.margins[k]) {
                    t.push(c);
                }
            }
            Dest::Fonts => match word {
                "f" => self.font_now.0 = n,
                "fcharset" => self.font_now.2 = charset_page(n),
                "cpg" => self.font_now.2 = u16::try_from(n).ok().filter(|p| *p > 0),
                _ => self.names_word(word, n),
            },
            Dest::Colors => match word {
                "red" => self.color_now[0] = Some(n.clamp(0, 255) as u8),
                "green" => self.color_now[1] = Some(n.clamp(0, 255) as u8),
                "blue" => self.color_now[2] = Some(n.clamp(0, 255) as u8),
                _ => {}
            },
            Dest::Styles => match word {
                "s" => self.style_now = (n, String::new(), true),
                "cs" | "ds" | "ts" => self.style_now = (n, String::new(), false),
                _ => self.names_word(word, n),
            },
            Dest::Lists => match word {
                "list" => {
                    if let Some((id, levels)) = self.list_now.replace((0, Vec::new())) {
                        self.lists.insert(id, levels);
                    }
                }
                "listlevel" => {
                    if let Some((_, levels)) = &mut self.list_now {
                        levels.push(0);
                    }
                }
                "levelnfc" | "levelnfcn" => {
                    if let Some(l) = self.list_now.as_mut().and_then(|(_, levels)| levels.last_mut()) {
                        *l = n;
                    }
                }
                "listid" => {
                    if let Some((id, _)) = &mut self.list_now {
                        *id = n;
                    }
                }
                _ => {}
            },
            Dest::Overrides => match word {
                "listid" => self.override_id = n,
                "ls" => {
                    self.overrides.insert(n, self.override_id);
                }
                _ => {}
            },
            Dest::Numbering => {
                let now = self.numbering_now.get_or_insert(List { numbered: true, level: 0 });
                match word {
                    "pnlvlblt" => now.numbered = false,
                    "pnlvlbody" | "pnlvlcont" => now.level = 0,
                    "pnlvl" => now.level = (n - 1).clamp(0, 8) as u8,
                    _ => {}
                }
            }
            Dest::Text => self.text_word(word, n, on, param),
        }
    }

    fn text_word(&mut self, word: &str, n: i32, on: bool, param: Option<i32>) {
        let st = &mut self.st;
        match word {
            // The document.
            "ansicpg" => self.page = u16::try_from(n).ok().filter(|p| *p > 0).unwrap_or(1252),
            "mac" => self.page = 10000,
            "pc" => self.page = 437,
            "pca" => self.page = 850,
            "deff" => {
                self.deff = n;
                st.font = n;
            }
            "uc" => st.uc = n.max(0),
            "u" => {
                if let Some(c) = self.unicode(n) {
                    self.text(c);
                }
            }
            // Characters.
            "plain" => {
                let own = self.stack.len() > st.pard_depth;
                st.plain(self.deff, own);
            }
            "b" => st.bold = on,
            "i" => st.italic = on,
            "ul" | "uld" | "uldb" | "ulw" | "ulth" | "uldash" | "uldashd" | "uldashdd" | "ulwave" | "ulhwave" | "ululdbwave" | "ulthd" | "ulthdash" => st.underline = on,
            "ulnone" => st.underline = false,
            "strike" | "striked" => st.strike = on,
            "v" | "deleted" => st.hidden = on,
            "fs" => (st.size, st.size_set) = (if param.is_some() { n.clamp(2, 3276) } else { 24 }, true),
            "f" => (st.font, st.font_set) = (n, true),
            "cf" => st.color = n.max(0) as usize,
            // Paragraphs.
            "pard" => {
                st.pard();
                st.pard_depth = self.stack.len();
            }
            "s" => st.style = n,
            "ql" => st.align = Align::Left,
            "qc" => st.align = Align::Center,
            "qr" => st.align = Align::Right,
            "qj" | "qd" => st.align = Align::Justify,
            "li" | "lin" => st.left = n,
            "fi" => st.first = n,
            "ri" | "rin" => st.right = n,
            "tqc" => st.tab_align = TabAlign::Center,
            "tqr" => st.tab_align = TabAlign::Right,
            "tqdec" => st.tab_align = TabAlign::Decimal,
            "tx" => {
                let align = std::mem::take(&mut st.tab_align);
                st.tabs.push(Tab { x: n.max(0) as f32 / 20.0, align });
            }
            // (A bar, not a stop.)
            "tb" => st.tab_align = TabAlign::Left,
            "ls" => st.ls = n,
            "ilvl" => st.ilvl = n,
            "outlinelevel" => st.outline = Some(n),
            "intbl" => st.intbl = true,
            "itap" => st.intbl = n > 0,
            "par" => self.end_paragraph(),
            "line" => self.text('\n'),
            // (A table in a cell: its cells a tab apart.)
            "tab" | "nestcell" => self.text('\t'),
            "trowd" => {
                // (What came before the table and no `\par` ended is a
                // paragraph of its own still, a picture alone, say.)
                if !self.st.intbl && !self.spans.is_empty() {
                    self.end_paragraph();
                }
                self.row_header = false;
                self.row_edges.clear();
            }
            "cellx" => self.row_edges.push(n),
            "trhdr" => self.row_header = true,
            "cell" => {
                // Its end: the formatting that holds at `\cell`. One of its
                // own (`{\plain … \cell}`) is that exactly, a size and a
                // font only as set; else its last paragraph's look comes
                // off, as its text's does.
                let own = self.st.own;
                let mut end = if own { self.own_formatting(self.styled()) } else { self.styled() };
                let p = self.take_paragraph();
                if !own {
                    unlook(&mut end, &look(p.kind));
                }
                self.cell.push(p);
                self.row.push(std::mem::take(&mut self.cell));
                self.row_ends.push(end);
            }
            "row" => self.end_row(),
            "emdash" => self.text('\u{2014}'),
            "endash" => self.text('\u{2013}'),
            "bullet" => self.text('\u{2022}'),
            "lquote" => self.text('\u{2018}'),
            "rquote" => self.text('\u{2019}'),
            "ldblquote" => self.text('\u{201C}'),
            "rdblquote" => self.text('\u{201D}'),
            "emspace" => self.text('\u{2003}'),
            "enspace" => self.text('\u{2002}'),
            "qmspace" => self.text('\u{2005}'),
            _ => {}
        }
    }

    /// `\par`: the paragraph ends; in a table, in its cell (a table ends
    /// at the first paragraph after it).
    fn end_paragraph(&mut self) {
        let p = self.take_paragraph();
        if self.st.intbl {
            self.cell.push(p);
        } else {
            self.end_table();
            self.paragraphs.push(p);
        }
    }

    /// `\row`: its cells (and any paragraphs not yet in one) a row of the
    /// table.
    fn end_row(&mut self) {
        if !self.cell.is_empty() {
            self.row.push(std::mem::take(&mut self.cell));
        }
        let row = std::mem::take(&mut self.row);
        let ends = std::mem::take(&mut self.row_ends);
        let table = self.table.get_or_insert_with(Table::default);
        if table.rows.is_empty() {
            table.header = self.row_header;
            // The columns as wide as the first row's cells.
            let mut last = 0;
            table.widths = self.row_edges.iter().map(|&e| std::mem::replace(&mut last, e).abs_diff(e) as f32).collect();
        }
        table.rows.push(row);
        table.ends.push(ends);
    }

    fn end_table(&mut self) {
        if let Some(t) = self.table.take() {
            self.paragraphs.push(Paragraph { table: Some(t), ..Paragraph::default() });
        }
    }

    /// The paragraph read so far: its kind (by its style's name, or its
    /// outline level), list, indent and alignment, and its text with what
    /// its kind looks like taken off.
    fn take_paragraph(&mut self) -> Paragraph {
        let st = &self.st;
        let name = self.styles.get(&st.style);
        let mut kind = name.map(|n| crate::docx::kind_of(n)).unwrap_or_default();
        if kind == Kind::Body
            && let Some(level) = st.outline.filter(|l| (0..9).contains(l))
        {
            kind = [Kind::Heading1, Kind::Heading2][..].get(level as usize).copied().unwrap_or(Kind::Heading3);
        }
        let list = if st.ls > 0 {
            let level = st.ilvl.clamp(0, 8);
            match self.overrides.get(&st.ls).and_then(|id| self.lists.get(id)) {
                Some(levels) => match levels.get(level as usize).copied().unwrap_or(0) {
                    NFC_NONE => None,
                    nfc => Some(List { numbered: nfc != NFC_BULLET, level: level as u8 }),
                },
                None => Some(List { numbered: false, level: level as u8 }),
            }
        } else {
            st.numbering
        };
        // Outside a list: whole levels, and the rest in points.
        let quote = if kind == Kind::Quote { LEVEL } else { 0 };
        let (indent, left, first, right) = if list.is_some() {
            (0, 0.0, 0.0, 0.0)
        } else {
            let left = (st.left - quote).max(0);
            let levels = (left / LEVEL).min(8);
            (levels as u8, (left - levels * LEVEL) as f32 / 20.0, st.first.max(0) as f32 / 20.0, (st.right - quote).max(0) as f32 / 20.0)
        };
        let mut tabs = st.tabs.clone();
        tabs.sort_by(|a, b| a.x.total_cmp(&b.x));
        let lk = look(kind);
        let mut spans = std::mem::take(&mut self.spans);
        // (The places of spans of their own come in order: one pass.)
        let mut own = std::mem::take(&mut self.own_spans).into_iter().peekable();
        for (k, s) in spans.iter_mut().enumerate() {
            if own.next_if_eq(&k).is_none() {
                unlook(s, &lk);
            }
        }
        Paragraph { kind, list, indent, align: st.align, spans, table: None, left, first, right, tabs, picture: None }
    }
}

/// A span with what its paragraph's kind looks like taken off, and a
/// link's look from its text: the formatting of its own.
fn unlook(s: &mut Span, lk: &Look) {
    if lk.bold {
        s.bold = false;
    }
    if lk.italic {
        s.italic = false;
    }
    if s.size == Some(lk.size) {
        s.size = None;
    }
    if lk.mono {
        s.monospace = true;
    }
    if s.link.is_some() && s.picture.is_none() {
        s.underline = false;
        if matches!(s.color, Some(LINK_BLUE) | Some([0, 0, 0xff])) {
            s.color = None;
        }
    }
}

/// The character formatting that holds, as a span has it: its font (a
/// monospaced one as `monospace`), colour and size.
fn formatting<'a>(st: &State, fonts: &'a HashMap<i32, (String, Option<u16>)>, deff: i32, colors: &[Option<[u8; 3]>]) -> (Option<&'a str>, bool, Option<[u8; 3]>, Option<f32>) {
    let (font, monospace) = match fonts.get(&st.font) {
        Some((name, _)) if st.font != deff => {
            if is_mono(name) {
                (None, true)
            } else {
                (Some(name.as_str()), false)
            }
        }
        _ => (None, false),
    };
    (font, monospace, colors.get(st.color).copied().flatten(), Some(st.size as f32 / 2.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut doc = crate::tests::sample();
        assert_eq!(read(&write(&doc).unwrap()).unwrap(), doc);
        // A picture's description, in any script, with a tab and a
        // break: as it was.
        for p in &mut doc.paragraphs {
            if let Some(pic) = &mut p.picture {
                pic.alt = "Ein Drucker {der alte}\\ 🖨 im Büro\tlinks\nunten".into();
            }
        }
        // A header with a character beyond the first 65,536 (two \u
        // halves in the file).
        doc.header[0] = "A🖨B".into();
        assert_eq!(read(&write(&doc).unwrap()).unwrap(), doc);
        // A header and footer set with nothing in them (pages with no
        // number) stay set, and none stays none.
        doc.header = Default::default();
        doc.footer = Default::default();
        assert_eq!(read(&write(&doc).unwrap()).unwrap(), doc);
        doc.page_set = false;
        assert_eq!(read(&write(&doc).unwrap()).unwrap(), doc);
        // A link and a font named beyond ASCII.
        let named = Span { link: Some("https://example.org/café".into()), font: Some("メイリオ".into()), ..Span::default().with_text("the café") };
        doc.paragraphs[2].spans.push(named);
        assert_eq!(read(&write(&doc).unwrap()).unwrap(), doc);
        // A table whose last cell ends in a picture, then an empty
        // paragraph and another table: two tables still, the picture once.
        let p = |text: &str| Paragraph { spans: vec![Span::default().with_text(text)], ..Paragraph::default() };
        let table = |widths: Vec<f32>, rows| Paragraph { table: Some(Table { widths, rows, ..Table::default() }), ..Paragraph::default() };
        let pictured = Paragraph { picture: Some(crate::tests::printer()), ..Paragraph::default() };
        doc.paragraphs = vec![table(vec![0.75, 0.25], vec![vec![vec![p("Logo")], vec![p("Sam"), pictured]]]), Paragraph::default(), table(vec![0.5, 0.5], vec![vec![vec![p("Kim")], vec![p("Zoe")]]])];
        assert_eq!(read(&write(&doc).unwrap()).unwrap(), doc);
    }

    /// The mark: a file the writer made passes; one changed anywhere, its
    /// mark not exactly as written, of a later version, in another place
    /// or twice, too large to check, or checked when asked to stop,
    /// doesn't; nor another program's file.
    #[test]
    fn the_mark() {
        let never = || false;
        let written = String::from_utf8(write(&crate::tests::sample()).unwrap()).unwrap();
        assert_eq!(check_mark(written.as_bytes(), &never), Ok(()));
        let mark = &written[HEADER.len()..HEADER.len() + MARK_LEN];
        let hex = &mark[MARK_START.len() + 2..MARK_START.len() + 66];
        let edited = |from: &str, to: &str| {
            assert!(written.contains(from), "{from}");
            written.replacen(from, to, 1).into_bytes()
        };
        // (A file whose mark's digest is made again, over what it has.)
        let remarked = |mut bytes: Vec<u8>| {
            let at = HEADER.len() + MARK_START.len() + 2;
            let digest = mark_digest(&bytes, &never).unwrap();
            bytes[at..at + 64].copy_from_slice(&digest);
            bytes
        };
        let check = |bytes: &[u8]| check_mark(bytes, &never);
        // Changed after the mark, and in the line before it.
        assert_eq!(check(&edited("A Title", "A Titld")), Err(Unmarked::Changed));
        assert_eq!(check(&edited("\\uc1", "\\uc2")), Err(Unmarked::Changed));
        assert_eq!(check(&remarked(edited("\\uc1", "\\uc2"))), Err(Unmarked::Changed));
        // The mark's word in the first line too: a second mark.
        assert_eq!(check(&remarked(edited("\\ansicpg1252", "\\olomark1234"))), Err(Unmarked::Twice));
        // The mark itself: its digits in capitals, one short or one over,
        // a space more, another line end.
        assert!(hex.bytes().any(|b| b.is_ascii_alphabetic()));
        assert_eq!(check(&edited(hex, &hex.to_ascii_uppercase())), Err(Unmarked::Changed));
        assert_eq!(check(&edited(hex, &hex[1..])), Err(Unmarked::Changed));
        assert_eq!(check(&edited(hex, &format!("{hex}0"))), Err(Unmarked::Changed));
        assert_eq!(check(&edited(hex, &format!(" {hex}"))), Err(Unmarked::Changed));
        assert_eq!(check(&edited(&format!("{hex}}}\n"), &format!("{hex}}}\r\n"))), Err(Unmarked::Changed));
        for version in ["01 ", " ", "-1 ", "4294967296 ", "99999999999 "] {
            assert_eq!(check(&edited("olomark1 ", &format!("olomark{version}"))), Err(Unmarked::Changed), "{version}");
        }
        // Another version's: not this build's to judge, whatever follows.
        assert_eq!(check(&edited("olomark1 ", "olomark2 ")), Err(Unmarked::Version(2)));
        assert_eq!(check(&edited("olomark1 ", "olomark0 ")), Err(Unmarked::Version(0)));
        assert_eq!(check(&edited("olomark1 ", "olomark2x")), Err(Unmarked::Version(2)));
        // In another place: after the font table, and before the end.
        let moved = written.replacen(mark, "", 1);
        assert_eq!(check(moved.replacen("{\\colortbl", &format!("{mark}{{\\colortbl"), 1).as_bytes()), Err(Unmarked::Elsewhere));
        assert_eq!(check(format!("{}{mark}}}\n", moved.strip_suffix("}\n").unwrap()).as_bytes()), Err(Unmarked::Elsewhere));
        // A second mark, the first's digest right.
        let twice = format!("{}{mark}}}\n", written.strip_suffix("}\n").unwrap()).into_bytes();
        assert_eq!(check(&remarked(twice)), Err(Unmarked::Twice));
        // Read as the reader reads: a binary's bytes and the two after
        // `\'` are no word, and a word right after either is one.
        let with = |group: &str| check(&remarked(format!("{}{group}}}\n", written.strip_suffix("}\n").unwrap()).into_bytes()));
        assert_eq!(with("{\\*\\x\\bin8 \\olomark}"), Ok(()));
        assert_eq!(with("{\\*\\x\\bin3 abc\\olomark}"), Err(Unmarked::Twice));
        assert_eq!(with("{\\*\\x\\'4\\olomark}"), Ok(()));
        assert_eq!(with("{\\*\\x\\'41\\olomark}"), Err(Unmarked::Twice));
        // Another program's file, and one too large to look at.
        assert_eq!(check(b"{\\rtf1\\ansi Hello\\par}"), Err(Unmarked::Absent));
        assert_eq!(check(&vec![0; MARK_LIMIT + 1]), Err(Unmarked::TooLarge));
        // Asked to stop, and asked again inside a word or a number
        // longer than a mebibyte.
        assert_eq!(check_mark(written.as_bytes(), &|| true), Err(Unmarked::Stopped));
        let asked = std::cell::Cell::new(0);
        let second = || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        };
        for &run in b"a7" {
            let mut long = b"{\\rtf1\\ansi \\x".to_vec();
            long.resize(long.len() + (3 << 20), run);
            asked.set(0);
            assert_eq!(check_mark(&long, &second), Err(Unmarked::Stopped), "{}", run as char);
        }
        // The mark's words as the document's text are text.
        let doc = Document { paragraphs: vec![Paragraph { spans: vec![Span::default().with_text(format!("\\olomark1 and {mark}"))], ..Default::default() }], ..Default::default() };
        assert_eq!(check(&write(&doc).unwrap()), Ok(()));
    }

    /// A cell's end in `{\plain … \cell}` is its own formatting: a
    /// `\pard` in a group before it ends with that group, and a
    /// monospaced font's name reads as `monospace`, as text's does.
    #[test]
    fn ends_of_their_own() {
        let doc =
            read(br"{\rtf1\deff0{\fonttbl{\f0 Times New Roman;}{\f1 Consolas;}}\trowd\cellx1000\cellx2000\pard\intbl A{\pard\intbl B}{\plain\fs24 \cell}\pard\intbl C{\plain\f1 \cell}\row}").unwrap();
        let t = doc.paragraphs[0].table.as_ref().expect("the table");
        assert_eq!(t.ends, [[Span { size: Some(12.0), ..Span::default() }, Span { monospace: true, ..Span::default() }]]);
    }

    /// A file this build wrote (the sample), kept: every later build
    /// takes it as unchanged and reads it as the document it was. (When
    /// the sample grows, compare this file with the sample as it was.)
    #[test]
    fn a_kept_file_passes() {
        let kept = include_bytes!("../testdata/rtf-mark-1.rtf");
        assert_eq!(check_mark(kept, &|| false), Ok(()));
        assert_eq!(read(kept).unwrap(), crate::tests::sample());
    }

    #[test]
    fn writes_ascii_only() {
        let doc = Document { paragraphs: vec![Paragraph { spans: vec![Span::default().with_text("naïve 😀 {x}\\")], ..Default::default() }], ..Default::default() };
        let out = write(&doc).unwrap();
        assert!(out.is_ascii());
        let back = read(&out).unwrap();
        assert_eq!(back.paragraphs[0].spans[0].text, "naïve 😀 {x}\\");
    }

    /// As Word writes it: code pages, a style sheet, a list table, a
    /// link, a picture (its older readers' copy left out), a table and a
    /// header.
    #[test]
    fn reads_what_word_writes() {
        let rtf = br#"{\rtf1\ansi\ansicpg1252\deff0\deflang1033{\fonttbl{\f0\froman\fcharset0 Times New Roman;}{\f1\fswiss\fcharset204{\*\falt Arial} Arial Cyr;}{\f2\fmodern\fcharset0 Consolas;}}
{\colortbl;\red0\green0\blue255;\red255\green0\blue0;}
{\stylesheet{\ql \li0\widctlpar\f0\fs24 \snext0 Normal;}{\s1\ql\outlinelevel0\b\fs48 \sbasedon0 \snext0 heading 1;}{\*\cs10 \additive Default Paragraph Font;}}
{\*\listtable{\list\listtemplateid1{\listlevel\levelnfc23\levelnfcn23{\leveltext\'01\u-3913 ?;}{\levelnumbers;}\fi-360\li720}{\listlevel\levelnfc0{\leveltext\'03\'01.;}{\levelnumbers\'01;}}\listid100}
{\list\listtemplateid2{\listlevel\levelnfc0\levelnfcn0{\leveltext\'02\'00.;}{\levelnumbers\'01;}}\listid200}}
{\*\listoverridetable{\listoverride\listid100\listoverridecount0\ls1}{\listoverride\listid200\listoverridecount0\ls2}}
{\info{\title Secret}{\author Someone}}
{\header \pard\plain Page header\par}
\pard\plain\s1\outlinelevel0\b\fs48 Caf\'e9 na\u239?ve\par
\pard\plain\fs24 Plain {\b bold} and {\cf2 red} {\f1 \'cf\'f0\'e8\'e2\'e5\'f2} {\f2 code}\par
{\listtext\'b7\tab}\pard\ls1\ilvl0\fi-360\li720 first\par
{\listtext 1.\tab}\pard\ls2\ilvl0\fi-360\li720 one\par
\pard\qc See {\field{\*\fldinst{HYPERLINK "https://example.com/"}}{\fldrslt{\ul\cf1 the site}}}.\par
{\*\shppict{\pict\pngblip\picw10\pich10 89504e470d0a}}{\nonshppict{\pict\wmetafile8 0100}}
\trowd\cellx1000\cellx2000\pard\intbl A1\cell B1\cell\row
\pard\li1440 \ldblquote quoted\rdblquote  \emdash  done\par
}"#;
        let doc = read(rtf).unwrap();
        assert_eq!(texts(&doc), ["Café naïve", "Plain bold and red Привет code", "first", "one", "See the site.", "", "A1\tB1", "\u{201C}quoted\u{201D} \u{2014} done"]);
        // The picture: its pixels at 96 per inch, centred as the
        // paragraph it's in was.
        let pic = doc.paragraphs[5].picture.as_ref().expect("the picture");
        assert_eq!((pic.data.len(), pic.width, pic.height, doc.paragraphs[5].align), (6, 7.5, 7.5, Align::Center));
        assert!(doc.paragraphs[6].table.is_some());
        assert_eq!(doc.font.as_deref(), Some("Times New Roman"));
        let p = &doc.paragraphs;
        assert_eq!(p[0].kind, Kind::Heading1);
        assert!(!p[0].spans[0].bold && p[0].spans[0].size == Some(24.0), "{:?}", p[0].spans[0]);
        assert!(p[1].spans.iter().any(|s| s.bold && s.text == "bold"));
        assert!(p[1].spans.iter().any(|s| s.color == Some([255, 0, 0]) && s.text == "red"));
        assert!(p[1].spans.iter().any(|s| s.font.as_deref() == Some("Arial Cyr")));
        assert!(p[1].spans.iter().any(|s| s.monospace && s.text == "code"));
        assert_eq!(p[2].list, Some(List { numbered: false, level: 0 }));
        assert_eq!(p[3].list, Some(List { numbered: true, level: 0 }));
        assert_eq!(p[4].align, Align::Center);
        let link = p[4].spans.iter().find(|s| s.text == "the site").unwrap();
        assert_eq!(link.link.as_deref(), Some("https://example.com/"));
        assert!(!link.underline && link.color.is_none());
        assert_eq!(p[7].indent, 2);
    }

    /// Each paragraph's text; a table's rows a line each, cells a tab
    /// apart.
    fn texts(doc: &Document) -> Vec<String> {
        doc.paragraphs
            .iter()
            .map(|p| match &p.table {
                Some(t) => t.rows.iter().map(|r| r.iter().map(|c| Table::cell_text(c)).collect::<Vec<_>>().join("\t")).collect::<Vec<_>>().join("\n"),
                None => p.spans.iter().map(|s| s.text.as_str()).collect(),
            })
            .collect()
    }

    #[test]
    fn reads_tables() {
        let rtf = br"{\rtf1\ansi\deff0{\fonttbl{\f0 Arial;}}
Before\par
\trowd\trhdr\cellx2000\cellx4000\pard\intbl {\b Name}\cell {\b Size}\cell\row
\trowd\cellx2000\cellx4000\pard\intbl one\par two\cell\pard\intbl\qr 12\cell\row
\pard After\par}";
        let doc = read(rtf).unwrap();
        assert_eq!(texts(&doc), ["Before", "Name\tSize\none two\t12", "After"]);
        let t = doc.paragraphs[1].table.as_ref().unwrap();
        assert!(t.header);
        assert_eq!(t.rows[1][0].len(), 2);
        assert_eq!(t.rows[1][1][0].align, Align::Right);
        assert!(t.rows[0][0][0].spans[0].bold);
    }

    #[test]
    fn reads_word_95_lists_and_surrogates() {
        let rtf = br"{\rtf1\ansi\deff0{\fonttbl{\f0 Arial;}}
{\pntext\f0\'b7\tab}{\*\pn\pnlvlblt\pnf0\pnindent0{\pntxtb\'b7}}\fi-720\li720 dot\par
\pard{\pntext 1.\tab}{\*\pn\pnlvlbody\pndec}\fi-720\li720 num\par
\pard\uc2 smile \u-10179\'3f\'3f\u-8704\'3f\'3f!\par}";
        let doc = read(rtf).unwrap();
        assert_eq!(doc.paragraphs[0].list, Some(List { numbered: false, level: 0 }));
        assert_eq!(doc.paragraphs[1].list, Some(List { numbered: true, level: 0 }));
        assert_eq!(doc.paragraphs[2].spans[0].text, "smile \u{1F600}!");
        assert_eq!(doc.paragraphs[2].list, None);
    }

    #[test]
    fn not_rtf() {
        assert!(read(b"hello").is_err());
    }
}

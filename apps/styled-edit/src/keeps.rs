//! What each format a styled document can be saved in keeps of it: the
//! Save panel's note under its Format pop-up (part 6 of the
//! file-attributes design), worked out on a worker once for each revision
//! of the document, for all three formats at once, and again by the save
//! itself for the text it writes.

use std::path::Path;

use olo_kit::file_panel::Note;

use crate::doc::{self, Align, Kind, Para, Run};

/// The formats a styled document is saved in, as the Save panel's Format
/// pop-up offers them (its options' ids are what agents choose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    Markdown,
    Rich,
    Plain,
}

impl Saved {
    /// The Format pop-up's options, in its order.
    pub const ALL: [Saved; 3] = [Saved::Markdown, Saved::Rich, Saved::Plain];

    pub fn id(self) -> &'static str {
        match self {
            Saved::Markdown => "md",
            Saved::Rich => "rtf",
            Saved::Plain => "txt",
        }
    }

    pub fn of_id(id: &str) -> Option<Saved> {
        Saved::ALL.into_iter().find(|s| s.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Saved::Markdown => "Markdown",
            Saved::Rich => "Rich Text (RTF)",
            Saved::Plain => "Plain Text",
        }
    }

    /// The extensions that say it, without the dot: the first is the one
    /// a name is given.
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Saved::Markdown => crate::markdown::EXTENSIONS,
            Saved::Rich => &["rtf"],
            Saved::Plain => &["txt"],
        }
    }

    /// The format a name says, by its extension (any case).
    pub fn of_name(path: &Path) -> Option<Saved> {
        let ext = path.extension()?.to_str()?.to_lowercase();
        Saved::ALL.into_iter().find(|s| s.extensions().contains(&ext.as_str()))
    }
}

/// What Markdown can't keep of a document, each named only when the
/// document has it, in the order the note lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lost {
    Fonts,
    Sizes,
    Colours,
    Underline,
    CodeStyles,
    Alignment,
    Indents,
    Tabs,
    ColumnWidths,
    PictureSizes,
    HeaderFooter,
    LineStart,
    Unreadable,
}

impl Lost {
    fn words(self) -> &'static str {
        match self {
            Lost::Fonts => olo_kit::tr!("fonts"),
            Lost::Sizes => olo_kit::tr!("text sizes"),
            Lost::Colours => olo_kit::tr!("colours"),
            Lost::Underline => olo_kit::tr!("underline"),
            Lost::CodeStyles => olo_kit::tr!("styles and links in code"),
            Lost::Alignment => olo_kit::tr!("alignment"),
            Lost::Indents => olo_kit::tr!("indents"),
            Lost::Tabs => olo_kit::tr!("tab stops"),
            Lost::ColumnWidths => olo_kit::tr!("table column widths"),
            Lost::PictureSizes => olo_kit::tr!("picture sizes"),
            Lost::HeaderFooter => olo_kit::tr!("header and footer"),
            Lost::LineStart => olo_kit::tr!("spaces or tabs at the start of a line"),
            Lost::Unreadable => olo_kit::tr!("unreadable pictures"),
        }
    }
}

/// What the three formats keep of one revision of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keeps {
    /// The revision (`Doc::generation`) it is for.
    pub generation: u64,
    /// What Markdown can't keep, but for the header and footer (which go
    /// where the file's folder can't keep them beside it: `lost`).
    pub markdown: Vec<Lost>,
    /// It has more than words: styles, paragraph settings, alignment or
    /// pictures (which Plain Text says it loses, in one sentence).
    pub more_than_words: bool,
    /// It has a header and footer (empty ones too: they print no page
    /// number).
    pub page: bool,
    /// Its header and footer are too long to be kept beside any file
    /// (`doc::PAGE_BYTES`): Markdown and Plain Text lose them anywhere.
    pub page_too_long: bool,
}

/// A loss: what Markdown can't keep, or Plain Text's one sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loss {
    Markdown(Vec<Lost>),
    Plain,
}

impl Keeps {
    /// What a save as `format` loses, `page_lost` when its folder can't
    /// keep the header and footer beside the file. None: nothing.
    pub fn lost(&self, format: Saved, page_lost: bool) -> Option<Loss> {
        let page = self.page && (page_lost || self.page_too_long);
        match format {
            Saved::Rich => None,
            Saved::Markdown => {
                let mut lost = self.markdown.clone();
                if page {
                    lost.push(Lost::HeaderFooter);
                    lost.sort();
                }
                (!lost.is_empty()).then_some(Loss::Markdown(lost))
            }
            Saved::Plain => (self.more_than_words || page).then_some(Loss::Plain),
        }
    }

    /// The note for `format`.
    pub fn note(&self, format: Saved, page_lost: bool) -> Note {
        match self.lost(format, page_lost) {
            None => Note::Keeps(kept_said(format).into()),
            Some(loss) => Note::Loses(loss.said().into()),
        }
    }
}

impl Loss {
    /// Whether this loss names nothing `shown` didn't: a save that loses
    /// no more than its note said goes ahead.
    pub fn within(&self, shown: Option<&Loss>) -> bool {
        match (self, shown) {
            (Loss::Plain, Some(Loss::Plain)) => true,
            (Loss::Markdown(lost), Some(Loss::Markdown(said))) => lost.iter().all(|l| said.contains(l)),
            _ => false,
        }
    }

    /// The note's sentence.
    pub fn said(&self) -> String {
        match self {
            Loss::Plain => olo_kit::tr!("Plain Text keeps only the text of this document.").to_owned(),
            Loss::Markdown(lost) => {
                let mut items = lost.iter().map(|l| l.words().to_owned());
                let first = items.next().unwrap_or_default();
                // (Joined by a template of its own, in each language's way.)
                let join = olo_kit::words::tr_keyed("List join: {}, {}", "{}, {}");
                let list = items.fold(first, |list, item| olo_kit::words::fill(join, &[&list, &item]));
                olo_kit::tr!("Markdown can’t keep: {}.", list)
            }
        }
    }
}

/// The note of a format that keeps everything in the document.
pub fn kept_said(format: Saved) -> &'static str {
    match format {
        Saved::Markdown => olo_kit::tr!("Markdown keeps everything in this document."),
        Saved::Rich => olo_kit::tr!("Rich Text keeps everything in this document."),
        Saved::Plain => olo_kit::tr!("Plain Text keeps everything in this document."),
    }
}

/// The note while the answer for this revision is being worked out.
pub fn checking() -> Note {
    Note::Checking(olo_kit::tr!("Checking what each format keeps…").into())
}

/// Whether text in a paragraph of `kind` is at the size its kind gives.
fn kind_size(kind: Kind, size: f32) -> bool {
    let mut s = doc::Style::default();
    kind.apply(&mut s);
    (s.size - size).abs() < 0.01
}

/// What the formats keep of the document (on a worker: it looks at its
/// pictures' files).
pub fn keeps(generation: u64, text: &str, runs: &[Run], paras: &[Para], align: Align, page: Option<&doc::Page>) -> Keeps {
    let mut lost = Vec::new();
    let mut add = |l: Lost| {
        if !lost.contains(&l) {
            lost.push(l);
        }
    };
    let mut at = 0;
    let mut starts = Vec::with_capacity(paras.len());
    for line in text.split('\n') {
        starts.push(at..at + line.len());
        at += line.len() + 1;
    }
    let para = |byte: usize| starts.partition_point(|r| r.end < byte).min(starts.len().saturating_sub(1));
    let mut more_than_words = align != Align::Left || paras.iter().any(|p| *p != Para::default());
    // (A Code paragraph holding a picture is written as an ordinary one,
    // its text in code spans, its styles and links as anywhere.)
    let pictured = crate::convert::pictured(text, &starts, runs);
    // (A table's row is never a code block's line.)
    let fenced = |i: usize| paras.get(i).is_some_and(|p| p.kind == Kind::Code && p.row.is_none()) && !pictured[i];
    at = 0;
    for r in runs {
        let (from, to) = (at, at + r.len);
        at = to;
        if r.len == 0 {
            continue;
        }
        let s = &r.style;
        if *s != doc::Style::default() {
            more_than_words = true;
        }
        // (A picture's run holds its pictures' characters. Anything else
        // in it, as an older build could leave it, is text, and is
        // written as text.)
        if let Some(pic) = &s.picture {
            let part = &text[from..to];
            if part.contains(olo_kit::editor::PICTURE) {
                // (Read as the save reads it: what it can't put in the
                // folder is unreadable here too.)
                let file = Path::new(&pic.path);
                match crate::pictures::usable(file) {
                    None => add(Lost::Unreadable),
                    Some((_, px)) => {
                        let (w, h) = crate::pictures::fit(px, 468.0, 600.0);
                        if (w - pic.width).abs() > 0.5 || (h - pic.height).abs() > 0.5 {
                            add(Lost::PictureSizes);
                        }
                    }
                }
            }
            if part.chars().all(|c| c == olo_kit::editor::PICTURE || c == '\n') {
                continue;
            }
        }
        if text[from..to].chars().all(|c| c == '\n') {
            continue;
        }
        if !s.family.is_empty() && s.family != doc::MONOSPACE {
            add(Lost::Fonts);
        }
        // (Against each paragraph it runs through: Markdown writes a
        // kind's size and no other, in code too, and a code block's text
        // with no marks.)
        let mut i = para(from);
        while let Some(line) = starts.get(i).filter(|line| line.start < to) {
            let slice = from.max(line.start)..to.min(line.end);
            if !slice.is_empty() {
                if !kind_size(paras.get(i).map_or(Kind::Body, |p| p.kind), s.size) {
                    add(Lost::Sizes);
                }
                if fenced(i) && (s.bold || s.italic || s.strikeout || s.link.is_some()) {
                    add(Lost::CodeStyles);
                }
            }
            i += 1;
        }
        // (A link's own colour is how Markdown shows a link.)
        if s.color.is_some_and(|c| s.link.is_none() || c != crate::convert::LINK) {
            add(Lost::Colours);
        }
        if s.underline && s.link.is_none() {
            add(Lost::Underline);
        }
    }
    if align != Align::Left || paras.iter().any(|p| p.align.is_some_and(|a| a != Align::Left)) {
        add(Lost::Alignment);
    }
    if paras.iter().any(|p| p.left != 0.0 || p.first != 0.0 || p.right != 0.0) {
        add(Lost::Indents);
    }
    if paras.iter().any(|p| !p.tabs.is_empty()) {
        add(Lost::Tabs);
    }
    if paras.iter().filter_map(|p| p.row.as_ref()).any(|row| row.columns.windows(2).any(|w| (w[0] - w[1]).abs() > 0.001)) {
        add(Lost::ColumnWidths);
    }
    // (Markdown takes spaces at a line's start away, but in a code block.)
    for (i, r) in starts.iter().enumerate() {
        let p = paras.get(i).cloned().unwrap_or_default();
        if !fenced(i) && p.row.is_none() && text[r.clone()].starts_with([' ', '\t']) {
            add(Lost::LineStart);
            break;
        }
    }
    lost.sort();
    Keeps { generation, markdown: lost, more_than_words, page: page.is_some(), page_too_long: page.is_some_and(|p| p.small().is_none()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{Style, Tab};

    fn run(len: usize, style: Style) -> Run {
        Run { len, style }
    }

    /// The Save panel's note names each thing a Markdown save would drop,
    /// in its order, and nothing Markdown writes: bold, a title's size, a
    /// link's underline and colour and code's font raise no warning. A
    /// size is checked in each paragraph a run goes through, code's too.
    /// The header and footer are named where the folder can't keep them
    /// beside the file, or anywhere when they are too long to be kept
    /// beside any, and there Plain Text says it keeps only the text even
    /// of a document of words alone.
    #[test]
    fn the_note_names_what_markdown_would_drop_and_nothing_else() {
        let in_kind = |kind: Kind| {
            let mut s = Style::default();
            kind.apply(&mut s);
            s
        };
        let link = Style { underline: true, color: Some(crate::convert::LINK), link: Some("https://example.org/map".into()), ..Style::default() };
        let kept = keeps(
            1,
            "Trip\nSee the map\nlet x = 1;",
            &[run(5, in_kind(Kind::Title)), run(8, Style::default()), run(3, link.clone()), run(1, Style::default()), run(10, in_kind(Kind::Code))],
            &[Para { kind: Kind::Title, ..Para::default() }, Para::default(), Para { kind: Kind::Code, ..Para::default() }],
            Align::Left,
            None,
        );
        assert_eq!(kept.lost(Saved::Markdown, true), None);
        assert_eq!(kept.lost(Saved::Plain, false), Some(Loss::Plain));

        let red = Style { color: Some([200, 40, 40]), ..Style::default() };
        let underlined = Style { underline: true, ..Style::default() };
        let indented = Para { left: 36.0, ..Para::default() };
        let centred = Para { align: Some(Align::Center), tabs: vec![Tab { x: 72.0, ..Tab::default() }], ..Para::default() };
        let page = doc::Page { header: [String::new(), "Trip".into(), String::new()], ..doc::Page::default() };
        let lossy = keeps(
            1,
            "  Indented\nRed\nUnder\nCentred\tTab",
            &[run(11, Style::default()), run(3, red), run(1, Style::default()), run(5, underlined), run(12, Style::default())],
            &[indented, Para::default(), Para::default(), centred],
            Align::Left,
            Some(&page),
        );
        let said = |loss: Option<Loss>| loss.map(|l| l.said());
        assert_eq!(said(lossy.lost(Saved::Markdown, false)).as_deref(), Some("Markdown can’t keep: colours, underline, alignment, indents, tab stops, spaces or tabs at the start of a line."));
        assert_eq!(
            said(lossy.lost(Saved::Markdown, true)).as_deref(),
            Some("Markdown can’t keep: colours, underline, alignment, indents, tab stops, header and footer, spaces or tabs at the start of a line.")
        );

        let words = keeps(1, "Words", &[run(5, Style::default())], &[Para::default()], Align::Left, Some(&page));
        assert_eq!(words.lost(Saved::Plain, false), None);
        assert_eq!(said(words.lost(Saved::Plain, true)).as_deref(), Some("Plain Text keeps only the text of this document."));
        let long = doc::Page { header: std::array::from_fn(|_| "😀".repeat(doc::PAGE_PART + 1)), footer: std::array::from_fn(|_| "😀".repeat(doc::PAGE_PART + 1)) };
        let words = keeps(1, "Words", &[run(5, Style::default())], &[Para::default()], Align::Left, Some(&long));
        assert_eq!(words.lost(Saved::Markdown, false), Some(Loss::Markdown(vec![Lost::HeaderFooter])));
        assert_eq!(words.lost(Saved::Plain, false), Some(Loss::Plain));

        let only = |text: &str, runs: &[Run], paras: &[Para]| keeps(1, text, runs, paras, Align::Left, None).lost(Saved::Markdown, false);
        let red_link = Style { color: Some([200, 40, 40]), ..link };
        assert_eq!(only("Map", &[run(3, red_link)], &[Para::default()]), Some(Loss::Markdown(vec![Lost::Colours])));
        // (One run from a body line into a title, at the body's size.)
        let title = Para { kind: Kind::Title, ..Para::default() };
        assert_eq!(only("Words\nTrip", &[run(10, Style::default())], &[Para::default(), title]), Some(Loss::Markdown(vec![Lost::Sizes])));
        let big_code = Style { size: 20.0, ..in_kind(Kind::Code) };
        assert_eq!(only("x = 1", &[run(5, big_code)], &[Para { kind: Kind::Code, ..Para::default() }]), Some(Loss::Markdown(vec![Lost::Sizes])));
    }
}

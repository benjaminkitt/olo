//! A styled document: the text and runs of styles over it (byte lengths
//! that add up to the text's), edited through [`Doc::edit`] (the editor's
//! typing), plus undo. Positions and selections are bytes.
//!
//! On disk a styled document is a Rich Text or Markdown file, which holds
//! its styles itself, or plain text. Only Wrap Lines and the header and
//! footer go in small extended attributes beside a file, where the file
//! system keeps them. The styles, paragraphs and alignment older builds
//! kept in attributes beside plain text (as BeOS kept them in BFS
//! attributes) are still read, and never written.

use std::{
    cell::Cell,
    fs::File,
    io::{self, Read},
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use olo_kit::{
    Font, Hsla, Rgba,
    editor::{self, PICTURE, Span},
    files::Identity,
    widgets::ruler,
};
use serde::{Deserialize, Serialize};

/// The sizes the Font menu offers (any size can be stored).
pub const SIZES: [f32; 10] = [9.0, 10.0, 11.0, 12.0, 14.0, 18.0, 24.0, 36.0, 48.0, 72.0];
pub const DEFAULT_SIZE: f32 = 12.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Style {
    /// A font family; empty is the system font.
    pub family: String,
    pub size: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    /// None is the document's text colour (black, or white in dark mode).
    pub color: Option<[u8; 3]>,
    /// Where the text links to (from an imported document; kept for
    /// exporting it again).
    pub link: Option<String>,
    /// A picture: the text is its character (`editor::PICTURE`).
    pub picture: Option<Picture>,
}

/// A picture in the text ([`Style::picture`]): its file and how big it
/// is shown.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Picture {
    /// Where its file is: from the document's folder when relative
    /// (`resolve`).
    #[serde(with = "crate::snapshot_path::file")]
    pub path: PathBuf,
    /// Points across and down.
    pub width: f32,
    pub height: f32,
    /// What it shows, for whoever can't see it.
    pub alt: String,
}

impl Picture {
    /// Its file, a relative path taken from `folder` (the document's).
    pub fn resolve(&self, folder: Option<&Path>) -> std::path::PathBuf {
        let p = Path::new(&self.path);
        match folder {
            Some(f) if p.is_relative() => f.join(p),
            _ => p.to_path_buf(),
        }
    }
}

impl Default for Style {
    fn default() -> Self {
        Style { family: String::new(), size: DEFAULT_SIZE, bold: false, italic: false, underline: false, strikeout: false, color: None, link: None, picture: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    /// Bytes of text this style covers.
    pub len: usize,
    pub style: Style,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

impl Align {
    /// How the editor lines rows up (justified rows from the left).
    pub fn to_kit(self) -> editor::Align {
        match self {
            Align::Left | Align::Justify => editor::Align::Left,
            Align::Center => editor::Align::Center,
            Align::Right => editor::Align::Right,
        }
    }
}

/// What a paragraph is: body text, a title or heading, a quotation or
/// code. Each has its size and spacing (`Kind::style`), and is what it
/// says in Markdown or HTML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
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

impl Kind {
    pub const ALL: [(Kind, &'static str, &'static str); 7] = [
        (Kind::Body, "Body", "body"),
        (Kind::Title, "Title", "title"),
        (Kind::Heading1, "Heading 1", "heading-1"),
        (Kind::Heading2, "Heading 2", "heading-2"),
        (Kind::Heading3, "Heading 3", "heading-3"),
        (Kind::Quote, "Quote", "quote"),
        (Kind::Code, "Code", "code"),
    ];

    /// What choosing it does to the text's style.
    pub fn apply(self, s: &mut Style) {
        let (size, bold, italic) = match self {
            Kind::Body => (DEFAULT_SIZE, false, false),
            Kind::Title => (28.0, true, false),
            Kind::Heading1 => (22.0, true, false),
            Kind::Heading2 => (18.0, true, false),
            Kind::Heading3 => (14.0, true, false),
            Kind::Quote => (DEFAULT_SIZE, false, true),
            Kind::Code => (DEFAULT_SIZE, false, false),
        };
        s.size = size;
        s.bold = bold;
        s.italic = italic;
        s.family = if self == Kind::Code {
            MONOSPACE.into()
        } else if s.family == MONOSPACE {
            String::new()
        } else {
            std::mem::take(&mut s.family)
        };
    }

    /// Space above and below it, in points.
    pub fn spacing(self) -> (f32, f32) {
        match self {
            Kind::Body | Kind::Code => (0.0, 0.0),
            Kind::Title => (6.0, 10.0),
            Kind::Heading1 => (14.0, 6.0),
            Kind::Heading2 => (12.0, 4.0),
            Kind::Heading3 => (10.0, 2.0),
            Kind::Quote => (4.0, 4.0),
        }
    }

    /// A heading or title is followed by body text (Return at its end).
    fn next(self) -> Kind {
        match self {
            Kind::Title | Kind::Heading1 | Kind::Heading2 | Kind::Heading3 => Kind::Body,
            k => k,
        }
    }
}

/// The family Code paragraphs are set in.
pub const MONOSPACE: &str = "monospace";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum List {
    #[default]
    None,
    Bullet,
    Number,
}

/// How a paragraph is set: its kind, a list it is in, how far it is
/// indented, its own alignment (else the document's), and whether it is
/// a table's row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Para {
    pub kind: Kind,
    pub list: List,
    pub level: u8,
    pub align: Option<Align>,
    pub row: Option<Row>,
    /// Set on the ruler, in points: indents beyond what its kind and
    /// level give (`left` and `right` added to theirs; `first`, the first
    /// line's, further in from the left one), and tab stops from the
    /// text's left edge, left to right.
    pub left: f32,
    pub first: f32,
    pub right: f32,
    pub tabs: Vec<Tab>,
}

/// A tab stop: where, and how it lines up the text after its tab.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Tab {
    pub x: f32,
    pub align: TabAlign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TabAlign {
    #[default]
    Left,
    Center,
    Right,
    Decimal,
}

impl TabAlign {
    pub fn to_kit(self) -> editor::TabAlign {
        use editor::TabAlign as A;
        match self {
            TabAlign::Left => A::Left,
            TabAlign::Center => A::Center,
            TabAlign::Right => A::Right,
            TabAlign::Decimal => A::Decimal,
        }
    }

    pub fn from_kit(a: editor::TabAlign) -> TabAlign {
        use editor::TabAlign as A;
        match a {
            A::Left => TabAlign::Left,
            A::Center => TabAlign::Center,
            A::Right => TabAlign::Right,
            A::Decimal => TabAlign::Decimal,
        }
    }
}

/// Where tabs go without stops of a paragraph's own: every half inch.
pub const TAB_EVERY: f32 = 36.0;

/// A table's row: its cells are the paragraph's text, a tab apart (so
/// the file's text is the table's, tab-separated). A table is the rows
/// one after another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Row {
    /// Each column's share of the width (equal ones when there aren't as
    /// many as cells).
    pub columns: Vec<f32>,
    /// The table's header row.
    pub header: bool,
}

impl Para {
    /// The indents its kind, level and list give (left, right), before
    /// the ruler's.
    pub fn base_indents(&self) -> (f32, f32) {
        let list = self.list != List::None;
        let quote = self.kind == Kind::Quote;
        let left = self.level as f32 * INDENT + if list { MARKER_ROOM } else { 0.0 } + if quote { INDENT } else { 0.0 };
        (left, if quote { INDENT } else { 0.0 })
    }

    /// Where its tabs go: its own stops, then one every half inch; code
    /// as code editors have it (every four spaces).
    pub fn tab_stops(&self) -> Option<editor::TabStops> {
        if self.kind == Kind::Code && self.tabs.is_empty() {
            return None;
        }
        let stops = self.tabs.iter().map(|t| editor::TabStop { x: t.x, align: t.align.to_kit() }).collect();
        Some(editor::TabStops { stops, every: TAB_EVERY })
    }

    /// What the ruler shows of it: its indents in all (from the text's
    /// edges) and its tabs.
    pub fn ruler(&self) -> ruler::Setting {
        let (l, r) = self.base_indents();
        ruler::Setting {
            indents: ruler::Indents { left: l + self.left, first: self.first, right: r + self.right },
            tabs: self.tabs.iter().map(|t| editor::TabStop { x: t.x, align: t.align.to_kit() }).collect(),
        }
    }

    /// The ruler's setting made its own: indents beyond its kind's and
    /// level's (none below them), and tabs.
    pub fn set_ruler(&mut self, s: &ruler::Setting) {
        let (l, r) = self.base_indents();
        self.left = (s.indents.left - l).max(0.0);
        self.first = s.indents.first.max(0.0);
        self.right = (s.indents.right - r).max(0.0);
        self.tabs = s.tabs.iter().map(|t| Tab { x: t.x, align: TabAlign::from_kit(t.align) }).collect();
    }
}

/// The deepest indent.
pub const MAX_LEVEL: u8 = 8;
/// An indent level, and the room a list's marker takes, in points.
pub const INDENT: f32 = 24.0;
pub const MARKER_ROOM: f32 = INDENT;

/// A step to undo: bytes `at..at + now` of the text were `was`, and of
/// the runs and the paragraphs' settings, what the step changed. (Only
/// what changed: a long document isn't copied for every word typed.)
#[derive(Clone)]
struct State {
    content: u64,
    at: usize,
    now: usize,
    was: String,
    /// The runs over the bytes the step changed (its text, the styles it
    /// set), by bytes.
    runs: Window<Run>,
    /// The paragraphs it changed, by index.
    paras: Window<Para>,
    /// Selection to restore.
    selection: Range<usize>,
    /// What to call it (Edit ▸ Undo *Typing*).
    name: String,
}

/// Part of a list as a step found it: from `at` to `tail` before the end
/// (in bytes for the runs, in paragraphs for theirs), `was`. What follows
/// is untouched by the step, so counting from the end finds the part
/// again, before the step or after it, however long it became.
#[derive(Clone)]
struct Window<T> {
    at: usize,
    tail: usize,
    was: Vec<T>,
}

/// What an edit did to the text: bytes `removed` became `inserted` bytes
/// (for the editor to lay out again).
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub removed: Range<usize>,
    pub inserted: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EditKind {
    Typing,
    Deleting,
    Other,
}

/// Undo restores text, styles and paragraphs together. Wrap Lines and
/// Header & Footer stay as the user set them, even across an Undo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Revision {
    content: u64,
    layout: u64,
}

pub struct Doc {
    text: String,
    runs: Vec<Run>,
    /// Where each run starts (to find one without walking them all).
    starts: Vec<usize>,
    /// Each paragraph's setting, and where it starts (a byte after a
    /// newline, or 0).
    paras: Vec<Para>,
    para_starts: Vec<usize>,
    pub align: Align,
    pub wrap: bool,
    /// What printed pages show above and below the text; None: they're
    /// numbered at the foot when there is more than one.
    pub page: Option<Page>,
    /// Style for text typed next at `typing.0` (bytes), set by a style
    /// command with nothing selected.
    pub typing: Option<(usize, Style)>,
    /// Text and styles last copied here, to paste with styles.
    clip: Option<(String, Vec<Run>)>,
    undo: Vec<State>,
    redo: Vec<State>,
    /// The next step's name, as the command making it says (`name_next`).
    naming: Option<String>,
    last_edit: Option<(EditKind, Instant, usize)>,
    /// Layout caches and outstanding requests need a new generation even on Undo.
    pub generation: u64,
    revision: Revision,
    /// None for unsaved drafts and when a write could not finish.
    pub saved_revision: Option<Revision>,
    /// Whether every paragraph is set as plain text, once found (asked
    /// at every body, by the Language menu).
    plain_paras: Cell<Option<bool>>,
    /// Each change to the text since last taken, where its lines are
    /// (for source code's syntax: `take_edits`); None: not kept.
    edits: Option<Vec<olo_kit::code::Edit>>,
}

/// The most characters a part of the header or footer takes (Header &
/// Footer's fields). Six parts with no control character in them stay
/// under 3 KiB as JSON, so the attribute beside a Markdown or plain text
/// file fits ext4's room for a file's attributes.
pub const PAGE_PART: usize = 120;

/// The longest header and footer, as JSON, kept beside a file: what six
/// parts of `PAGE_PART` characters make at most (JSON writes a character
/// past U+FFFF in four bytes, `"` and `\` in two, and the fields drop
/// the control characters it writes in six), with the JSON around them.
/// A longer one (an older document's, or one another program wrote) is
/// kept only in the window and in Rich Text.
pub const PAGE_BYTES: usize = 6 * PAGE_PART * 4 + r#"{"header":["","",""],"footer":["","",""]}"#.len();

/// Paragraph `i`'s number in its numbered list, as the editor shows it
/// (and Markdown's writer counts, in one pass): items at its level
/// before it, back to one of another kind there or to a paragraph
/// outside the list.
pub fn list_number(paras: &[Para], i: usize) -> usize {
    let Some(level) = paras.get(i).map(|p| p.level) else { return 1 };
    let mut n = 1;
    for p in paras[..i].iter().rev() {
        if p.list == List::None || p.level < level {
            break;
        }
        if p.level == level {
            if p.list != List::Number {
                break;
            }
            n += 1;
        }
    }
    n
}

/// What each printed page shows above and below its text: left, centre
/// and right parts, where `{page}` and `{pages}` stand for the page's
/// number and how many there are (as `olo_richtext::Document` has them).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Page {
    #[serde(default)]
    pub header: [String; 3],
    #[serde(default)]
    pub footer: [String; 3],
}

impl Page {
    /// Its JSON, when that is no longer than `PAGE_BYTES`: what is kept
    /// beside a file.
    pub fn small(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(self).ok().filter(|v| v.len() <= PAGE_BYTES)
    }

    /// Page `page` of `pages`'s text for `part`.
    pub fn fill(part: &str, page: usize, pages: usize) -> String {
        part.replace("{page}", &page.to_string()).replace("{pages}", &pages.to_string())
    }
}

/// Merge neighbouring runs of the same style and drop empty ones.
fn normalize(runs: &mut Vec<Run>) {
    let mut out: Vec<Run> = Vec::with_capacity(runs.len());
    for r in runs.drain(..) {
        if r.len == 0 {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.style == r.style => last.len += r.len,
            _ => out.push(r),
        }
    }
    *runs = out;
}

/// Split `runs` so a run boundary falls at byte `at`; returns the index of
/// the run starting there.
fn split_at(runs: &mut Vec<Run>, at: usize) -> usize {
    let mut pos = 0;
    for i in 0..runs.len() {
        if pos == at {
            return i;
        }
        let end = pos + runs[i].len;
        if at < end {
            let tail = Run { len: end - at, style: runs[i].style.clone() };
            runs[i].len = at - pos;
            runs.insert(i + 1, tail);
            return i + 1;
        }
        pos = end;
    }
    runs.len()
}

impl Doc {
    pub fn new(text: String, runs: Option<Vec<Run>>) -> Doc {
        Doc::with_paras(text, runs, None)
    }

    /// A document with its paragraphs set as `paras` says (dropped unless
    /// there is one for each).
    pub fn with_paras(text: String, runs: Option<Vec<Run>>, paras: Option<Vec<Para>>) -> Doc {
        let mut runs = runs.unwrap_or_default();
        // Styles that don't fit the text (edited elsewhere) are dropped.
        let fits = runs.iter().try_fold(0usize, |pos, run| pos.checked_add(run.len).filter(|&end| text.is_char_boundary(end))) == Some(text.len());
        if !fits {
            runs = vec![Run { len: text.len(), style: Style::default() }];
        }
        normalize(&mut runs);
        let count = text.bytes().filter(|&b| b == b'\n').count() + 1;
        let paras = paras.filter(|p| p.len() == count).unwrap_or_else(|| vec![Para::default(); count]);
        let mut d = Doc {
            text,
            runs,
            starts: Vec::new(),
            paras,
            para_starts: Vec::new(),
            align: Align::Left,
            wrap: true,
            page: None,
            typing: None,
            clip: None,
            undo: Vec::new(),
            redo: Vec::new(),
            naming: None,
            last_edit: None,
            generation: 1,
            revision: Revision::default(),
            saved_revision: Some(Revision::default()),
            plain_paras: Cell::new(None),
            edits: None,
        };
        d.index_runs();
        d.index_paras();
        d
    }

    fn index_paras(&mut self) {
        self.para_starts.clear();
        self.para_starts.push(0);
        self.para_starts.extend(self.text.match_indices('\n').map(|(i, _)| i + 1));
        debug_assert_eq!(self.para_starts.len(), self.paras.len());
    }

    pub fn paras(&self) -> &[Para] {
        &self.paras
    }

    /// Whether it's plain text: no styles, paragraph settings or
    /// alignment of its own (nothing lost shown as code or Markdown).
    pub fn is_plain(&self) -> bool {
        // (Runs side by side differ, so this looks at two at most.)
        self.align == Align::Left && self.runs.iter().all(|r| r.style == Style::default()) && self.plain_paras()
    }

    fn plain_paras(&self) -> bool {
        if let Some(plain) = self.plain_paras.get() {
            return plain;
        }
        let plain = self.paras.iter().all(|p| *p == Para::default());
        self.plain_paras.set(Some(plain));
        plain
    }

    /// Keep each change to the text, for [`take_edits`](Self::take_edits)
    /// (source code's syntax follows them), or stop.
    pub fn keep_edits(&mut self, on: bool) {
        self.edits = on.then(Vec::new);
    }

    /// The changes to the text since last taken, in order.
    pub fn take_edits(&mut self) -> Vec<olo_kit::code::Edit> {
        self.edits.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Bytes `removed` are about to become `inserted`: kept, if changes
    /// are, with where they are in lines (from the paragraphs' starts).
    fn note_edit(&mut self, removed: &Range<usize>, inserted: &str) {
        if self.edits.is_none() {
            return;
        }
        let place = |at: usize| {
            let i = self.para_index(at);
            (i, at - self.para_starts[i])
        };
        let e = olo_kit::code::Edit::new(removed.clone(), inserted, place(removed.start), place(removed.end));
        if let Some(v) = self.edits.as_mut() {
            v.push(e);
        }
    }

    /// The paragraph holding byte `at` (a newline belongs to the one it
    /// ends).
    pub fn para_index(&self, at: usize) -> usize {
        self.para_starts.partition_point(|&s| s <= at).saturating_sub(1)
    }

    /// Paragraph `i`'s bytes, without its newline.
    pub fn para_range(&self, i: usize) -> Range<usize> {
        let start = self.para_starts[i];
        let end = self.para_starts.get(i + 1).map_or(self.text.len(), |&n| {
            let lf = n - 1;
            lf - usize::from(lf > start && self.text.as_bytes()[lf - 1] == b'\r')
        });
        start..end
    }

    /// The paragraphs bytes `range` touch.
    pub fn paras_in(&self, range: Range<usize>) -> Range<usize> {
        self.para_index(range.start)..self.para_index(range.end) + 1
    }

    /// Paragraph `i`'s number in its list (1 for the first of a numbered
    /// list at its level, counting on past deeper items under it).
    pub fn number(&self, i: usize) -> usize {
        list_number(&self.paras, i)
    }

    /// How paragraph `i` is drawn: indents, spacing, alignment, marker.
    pub fn format(&self, i: usize, align: Align) -> editor::Paragraph {
        let p = &self.paras[i];
        let (above, below) = p.kind.spacing();
        let (base_left, base_right) = p.base_indents();
        let left = base_left + p.left.max(0.0);
        let marker = match p.list {
            List::None => None,
            List::Bullet => Some(["•", "◦", "▪"][p.level as usize % 3].to_owned()),
            List::Number => Some(format!("{}.", self.number(i))),
        };
        let a = p.align.unwrap_or(align);
        let halign = Some(a.to_kit());
        if let Some(r) = &p.row {
            return editor::Paragraph {
                left: p.level as f32 * INDENT,
                align: halign,
                justify: Some(a == Align::Justify),
                row: Some(editor::Row { columns: r.columns.clone(), header: r.header, cells: None, aligns: Vec::new() }),
                ..Default::default()
            };
        }
        editor::Paragraph {
            left,
            first: p.first.max(0.0),
            right: base_right + p.right.max(0.0),
            above,
            below,
            align: halign,
            justify: Some(a == Align::Justify),
            marker,
            row: None,
            tabs: p.tab_stops(),
            // (Its pictures' images are the window's: `Styled::paragraph`.)
            pictures: Vec::new(),
            ..Default::default()
        }
    }

    /// Change the paragraphs bytes `range` touch with `f`, as one step to
    /// undo.
    pub fn set_paras(&mut self, range: Range<usize>, selection: Range<usize>, f: impl Fn(&mut Para)) {
        let r = self.paras_in(range);
        let mut changed = self.paras[r.clone()].to_vec();
        for p in &mut changed {
            f(p);
        }
        if changed[..] == self.paras[r.clone()] {
            return;
        }
        let bytes = self.para_range(r.start).start..self.para_range(r.end - 1).end;
        self.push_undo(selection.start..selection.start, 0, selection, "Paragraph", bytes);
        self.last_edit = None;
        self.paras.splice(r, changed);
        self.plain_paras.set(None);
        self.redo.clear();
        self.content_changed();
    }

    /// Set the paragraphs bytes `range` touch as `kind`, their text
    /// restyled to match, as one step to undo.
    pub fn set_kind(&mut self, range: Range<usize>, selection: Range<usize>, kind: Kind) {
        let r = self.paras_in(range.clone());
        let bytes = self.para_range(r.start).start..self.para_range(r.end - 1).end;
        self.push_undo(selection.start..selection.start, 0, selection, "Paragraph Style", bytes.clone());
        self.last_edit = None;
        for p in &mut self.paras[r] {
            p.kind = kind;
        }
        self.plain_paras.set(None);
        if !bytes.is_empty() {
            let start = split_at(&mut self.runs, bytes.start);
            let end = split_at(&mut self.runs, bytes.end);
            for run in &mut self.runs[start..end] {
                kind.apply(&mut run.style);
            }
            normalize(&mut self.runs);
            self.index_runs();
        }
        // Typed next in an empty one: in its style. (Text typed beside a
        // picture is text.)
        if bytes.is_empty() {
            let mut style = self.style_at(bytes.start);
            kind.apply(&mut style);
            style.picture = None;
            self.typing = Some((bytes.start, style));
        }
        self.redo.clear();
        self.content_changed();
    }

    fn index_runs(&mut self) {
        self.starts.clear();
        let mut pos = 0;
        for r in &self.runs {
            self.starts.push(pos);
            pos += r.len;
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    pub fn edited(&self) -> bool {
        Some(self.revision) != self.saved_revision
    }

    /// Capture the revision going to disk before the writer starts.
    /// Further typing must leave this point reachable by Undo.
    pub fn revision_for_save(&mut self) -> Revision {
        self.last_edit = None;
        self.revision
    }

    pub fn layout_changed(&mut self) {
        self.generation += 1;
        self.revision.layout = self.generation;
    }

    fn content_changed(&mut self) {
        self.generation += 1;
        self.revision.content = self.generation;
    }

    /// The style of the character before byte `at` (what typing there
    /// continues), or after it at the start.
    pub fn style_at(&self, at: usize) -> Style {
        if let Some((pos, style)) = &self.typing
            && *pos == at
        {
            return style.clone();
        }
        // The run with the character before `at` (the first, at 0).
        let i = if at == 0 { 0 } else { self.starts.partition_point(|&s| s < at).saturating_sub(1) };
        self.runs.get(i).or(self.runs.last()).map(|r| r.style.clone()).unwrap_or_default()
    }

    /// The text became `new` (a test's way of typing): what was replaced
    /// goes through [`edit`](Self::edit).
    #[cfg(test)]
    pub fn sync(&mut self, new: &str, selection: Range<usize>) {
        let (removed, inserted) = editor::difference(&self.text, new);
        let inserted = new[removed.start..removed.start + inserted].to_owned();
        self.edit(removed, &inserted, selection);
    }

    /// Replace bytes `removed` with `inserted`, as typed: the styles move
    /// to match, and typing (or deleting) runs together into one step to
    /// undo. `selection` is the selection before the change, for undo.
    pub fn edit(&mut self, removed: Range<usize>, inserted: &str, selection: Range<usize>) {
        if removed.is_empty() && inserted.is_empty() {
            return;
        }
        let p = removed.start;
        // Typing over a selection starts a step that what's typed next
        // joins, so one undo brings the selection back.
        let kind = match (removed.is_empty(), inserted.chars().count()) {
            // A named edit such as Paste is a separate undo step even
            // when it inserts one letter between two typed letters.
            _ if self.naming.is_some() => EditKind::Other,
            (_, 1) if !inserted.contains(char::is_whitespace) => EditKind::Typing,
            (false, 0) if removed.len() <= 4 => EditKind::Deleting,
            _ => EditKind::Other,
        };
        let joins = matches!(self.last_edit, Some((k, t, at)) if k == kind && kind != EditKind::Other
            && t.elapsed() < Duration::from_secs(2)
            && (at == p || at == removed.end))
            && (kind != EditKind::Typing || removed.is_empty())
            && !self.undo.is_empty();
        if joins {
            self.extend_undo(removed.clone(), inserted.len());
        } else {
            let name = match kind {
                EditKind::Typing => "Typing",
                EditKind::Deleting => "Delete",
                EditKind::Other if inserted.is_empty() => "Delete",
                EditKind::Other => "Typing",
            };
            self.push_undo(removed.clone(), inserted.len(), selection, name, removed.clone());
        }
        self.last_edit = Some((kind, Instant::now(), p + inserted.len()));
        self.splice(removed, inserted);
        self.redo.clear();
        self.content_changed();
    }

    /// Replace bytes `removed` with `inserted` in the text and the runs.
    /// Pasting what was copied here brings its styles; other text takes
    /// the pending typing style, the style of what it replaces, or the
    /// style of the character before it.
    fn splice(&mut self, removed: Range<usize>, inserted: &str) {
        let p = removed.start;
        let added = match &self.clip {
            Some((text, runs)) if text == inserted => runs.clone(),
            _ => {
                let style = match &self.typing {
                    Some((pos, style)) if *pos == p => style.clone(),
                    _ => {
                        let mut s = if removed.is_empty() { self.style_at(p) } else { self.style_at(p + self.text[p..].chars().next().map_or(0, char::len_utf8)) };
                        // (Text typed beside a picture is text.)
                        s.picture = None;
                        s
                    }
                };
                vec![Run { len: inserted.len(), style }]
            }
        };
        self.splice_runs(removed, inserted, added);
    }

    fn splice_runs(&mut self, removed: Range<usize>, inserted: &str, added: Vec<Run>) {
        self.note_edit(&removed, inserted);
        let p = removed.start;
        let start = split_at(&mut self.runs, removed.start);
        let end = split_at(&mut self.runs, removed.end);
        self.runs.splice(start..end, added);
        normalize(&mut self.runs);
        // The paragraphs the removed bytes spanned become one (the
        // first's setting); newlines put back in their place start ones set
        // as those were (a table's rows stay rows when the text between
        // goes), and any more start ones set like the first (body text
        // after a heading's end).
        let (p0, p1) = (self.para_index(removed.start), self.para_index(removed.end));
        let first = self.paras[p0].clone();
        let at_end = self.para_range(p1).end == removed.end;
        let new_starts: Vec<usize> = inserted.match_indices('\n').map(|(i, _)| p + i + 1).collect();
        let next = if at_end && inserted.ends_with('\n') { Para { kind: first.kind.next(), ..first.clone() } } else { first.clone() };
        let were = &self.paras[p0 + 1..p1 + 1];
        let mut added_paras: Vec<Para> = (0..new_starts.len()).map(|k| were.get(k).cloned().unwrap_or_else(|| first.clone())).collect();
        if new_starts.len() > were.len()
            && let Some(last) = added_paras.last_mut()
        {
            *last = next;
        }
        let delta = inserted.len() as isize - removed.len() as isize;
        // Still plain if what came was (what went was); still not if
        // none went (only some came).
        match self.plain_paras.get() {
            Some(true) if added_paras.iter().all(|p| *p == Para::default()) => {}
            Some(false) if p1 == p0 => {}
            _ => self.plain_paras.set(None),
        }
        self.paras.splice(p0 + 1..p1 + 1, added_paras);
        let n = new_starts.len();
        self.para_starts.splice(p0 + 1..p1 + 1, new_starts);
        for s in &mut self.para_starts[p0 + 1 + n..] {
            *s = (*s as isize + delta) as usize;
        }
        self.text.replace_range(removed, inserted);
        if self.runs.is_empty() && !self.text.is_empty() {
            self.runs.push(Run { len: self.text.len(), style: Style::default() });
        }
        self.index_runs();
        debug_assert_eq!(self.runs.iter().map(|r| r.len).sum::<usize>(), self.text.len());
        // Typing at the remembered spot used the pending style; it moves on.
        self.typing = self.typing.take().filter(|(pos, _)| *pos == p && inserted.is_empty());
    }

    /// Replace every range (bytes, in order, not overlapping) with `with`,
    /// as one undoable step.
    pub fn replace_all(&mut self, ranges: &[Range<usize>], with: &str, selection: Range<usize>) -> Option<Change> {
        let (first, last) = (ranges.first()?, ranges.last()?);
        let removed = first.start..last.end;
        let inserted = removed.len() + ranges.len() * with.len() - ranges.iter().map(|r| r.len()).sum::<usize>();
        self.push_undo(removed.clone(), inserted, selection, if ranges.len() > 1 { "Replace All" } else { "Replace" }, removed.clone());
        self.last_edit = None;
        self.typing = None;
        for r in ranges.iter().rev() {
            self.splice(r.clone(), with);
        }
        self.redo.clear();
        self.content_changed();
        Some(Change { removed, inserted })
    }

    /// Before bytes `removed` become `inserted` bytes, and the styles and
    /// paragraphs over bytes `touched` change: a step to undo it.
    fn push_undo(&mut self, removed: Range<usize>, inserted: usize, selection: Range<usize>, name: &str, touched: Range<usize>) {
        let name = self.naming.take().unwrap_or_else(|| name.to_owned());
        // (A step that leaves the text alone is where it sets, wherever
        // the selection is.)
        let text = !removed.is_empty() || inserted > 0;
        let bytes = if text { removed.start.min(touched.start)..removed.end.max(touched.end) } else { touched };
        let p = self.para_index(bytes.start);
        let mut step = State {
            content: self.revision.content,
            at: removed.start,
            now: inserted,
            was: self.text[removed].to_owned(),
            runs: Window { at: bytes.start, tail: self.text.len() - bytes.start, was: Vec::new() },
            paras: Window { at: p, tail: self.paras.len() - p, was: Vec::new() },
            selection,
            name,
        };
        if text || !bytes.is_empty() {
            self.widen(&mut step, bytes);
        }
        self.undo.push(step);
        // Plenty, without keeping every keystroke of a long session.
        if self.undo.len() > 500 {
            self.undo.remove(0);
        }
    }

    /// Before bytes `removed` become `inserted` bytes, next to (or in) what
    /// the last step changed: that step takes this in too.
    fn extend_undo(&mut self, removed: Range<usize>, inserted: usize) {
        let Some(mut top) = self.undo.pop() else { return };
        let (lo, hi) = (removed.start.min(top.at), removed.end.max(top.at + top.now));
        let mut was = String::with_capacity(hi - lo);
        was.push_str(&self.text[lo..top.at]);
        was.push_str(&top.was);
        was.push_str(&self.text[(top.at + top.now).min(hi)..hi]);
        top.was = was;
        top.now = hi - lo - removed.len() + inserted;
        top.at = lo;
        self.widen(&mut top, removed);
        self.undo.push(top);
    }

    /// Step `s` (the one being taken) takes in the runs over bytes `bytes`
    /// and the paragraphs they touch, as they are (the step hasn't changed
    /// them yet).
    fn widen(&self, s: &mut State, bytes: Range<usize>) {
        let (at, end) = (s.runs.at, self.text.len() - s.runs.tail);
        let (lo, hi) = (bytes.start.min(at), bytes.end.max(end));
        if (lo, hi) != (at, end) {
            let mut was = self.runs_over(lo..at);
            was.append(&mut s.runs.was);
            was.extend(self.runs_over(end..hi));
            s.runs = Window { at: lo, tail: self.text.len() - hi, was };
        }
        self.widen_paras(s, self.paras_in(bytes));
    }

    /// Step `s` takes in paragraphs `r` as they are.
    fn widen_paras(&self, s: &mut State, r: Range<usize>) {
        let (at, end) = (s.paras.at, self.paras.len() - s.paras.tail);
        if at == end && s.paras.was.is_empty() {
            // None yet: these, wherever they are.
            s.paras = Window { at: r.start, tail: self.paras.len() - r.end, was: self.paras[r].to_vec() };
            return;
        }
        let (lo, hi) = (r.start.min(at), r.end.max(end));
        if (lo, hi) == (at, end) {
            return;
        }
        let mut was = Vec::with_capacity(hi - lo - (end - at) + s.paras.was.len());
        was.extend_from_slice(&self.paras[lo..at]);
        was.append(&mut s.paras.was);
        was.extend_from_slice(&self.paras[end..hi]);
        s.paras = Window { at: lo, tail: self.paras.len() - hi, was };
    }

    /// The runs over bytes `r`, cut to it.
    fn runs_over(&self, r: Range<usize>) -> Vec<Run> {
        let mut out = Vec::new();
        if r.is_empty() {
            return out;
        }
        let mut i = self.starts.partition_point(|&s| s <= r.start).saturating_sub(1);
        while i < self.runs.len() && self.starts[i] < r.end {
            let (a, b) = (self.starts[i].max(r.start), (self.starts[i] + self.runs[i].len).min(r.end));
            if b > a {
                out.push(Run { len: b - a, style: self.runs[i].style.clone() });
            }
            i += 1;
        }
        out
    }

    /// Change the style over `range` (bytes) with `f`. With nothing
    /// selected, the change applies to what is typed next there.
    pub fn restyle(&mut self, range: Range<usize>, selection: Range<usize>, f: impl Fn(&mut Style)) {
        if range.is_empty() {
            let mut style = self.style_at(range.start);
            f(&mut style);
            // (Text typed beside a picture is text.)
            style.picture = None;
            self.typing = Some((range.start, style));
            return;
        }
        self.push_undo(range.start..range.start, 0, selection, "Style", range.clone());
        self.last_edit = None;
        let start = split_at(&mut self.runs, range.start);
        let end = split_at(&mut self.runs, range.end);
        for r in &mut self.runs[start..end] {
            f(&mut r.style);
        }
        normalize(&mut self.runs);
        self.index_runs();
        self.redo.clear();
        self.content_changed();
    }

    /// Move bytes `from` to byte `to` (of the text before the move),
    /// styles and all, as one undoable step (text dragged within the
    /// document). Where it went, in bytes.
    pub fn move_text(&mut self, from: Range<usize>, to: usize, selection: Range<usize>) -> Range<usize> {
        if (from.start..=from.end).contains(&to) {
            return from;
        }
        let text = self.text[from.clone()].to_owned();
        let clip = self.clip.take();
        self.copied(from.clone());
        let region = from.start.min(to)..from.end.max(to);
        self.push_undo(region.clone(), region.len(), selection, "Move", region.clone());
        self.last_edit = None;
        self.typing = None;
        self.splice(from.clone(), "");
        let at = if to > from.end { to - from.len() } else { to };
        self.splice(at..at, &text);
        self.clip = clip;
        self.redo.clear();
        self.content_changed();
        at..at + text.len()
    }

    /// Remember a copy, so pasting it here keeps its styles.
    pub fn copied(&mut self, range: Range<usize>) {
        let text = self.text[range.clone()].to_owned();
        let mut runs = self.runs.clone();
        let start = split_at(&mut runs, range.start);
        let end = split_at(&mut runs, range.end);
        self.clip = Some((text, runs[start..end].to_vec()));
    }

    /// The step the command about to run makes, named (Edit ▸ Undo *Bold*)
    /// in place of what the edit would call it; `None` again after.
    pub fn name_next(&mut self, name: Option<&str>) {
        self.naming = name.map(str::to_owned);
    }

    /// What Undo and Redo would take back, by name.
    pub fn undo_name(&self) -> Option<&str> {
        self.undo.last().map(|s| s.name.as_str())
    }

    pub fn redo_name(&self) -> Option<&str> {
        self.redo.last().map(|s| s.name.as_str())
    }

    /// Step back; returns the selection to show and what changed.
    pub fn undo(&mut self, selection: Range<usize>) -> Option<(Range<usize>, Change)> {
        let prev = self.undo.pop()?;
        let (to, change) = self.restore(prev, selection, false);
        Some((to, change))
    }

    pub fn redo(&mut self, selection: Range<usize>) -> Option<(Range<usize>, Change)> {
        let next = self.redo.pop()?;
        Some(self.restore(next, selection, true))
    }

    /// Put `s` back, keeping what it replaces on the other stack.
    fn restore(&mut self, s: State, selection: Range<usize>, redoing: bool) -> (Range<usize>, Change) {
        let removed = s.at..s.at + s.now;
        // Each window as it is now, swapped for what it was.
        let (a, b) = (s.runs.at, self.text.len() - s.runs.tail);
        let (i, j) = (split_at(&mut self.runs, a), split_at(&mut self.runs, b));
        let runs: Vec<Run> = self.runs.splice(i..j, s.runs.was).collect();
        normalize(&mut self.runs);
        let paras: Vec<Para> = self.paras.splice(s.paras.at..self.paras.len() - s.paras.tail, s.paras.was).collect();
        self.plain_paras.set(None);
        let back = State {
            content: self.revision.content,
            at: s.at,
            now: s.was.len(),
            was: self.text[removed.clone()].to_owned(),
            runs: Window { was: runs, ..s.runs },
            paras: Window { was: paras, ..s.paras },
            selection,
            name: s.name,
        };
        self.note_edit(&removed, &s.was);
        self.text.replace_range(removed.clone(), &s.was);
        self.index_runs();
        self.index_paras();
        if redoing {
            self.undo.push(back)
        } else {
            self.redo.push(back)
        }
        self.last_edit = None;
        self.typing = None;
        self.generation += 1;
        self.revision.content = s.content;
        (s.selection, Change { removed, inserted: s.was.len() })
    }

    /// Put picture `pic` in place of bytes `range`: its character in the
    /// style around it, as one step to undo.
    pub fn insert_picture(&mut self, range: Range<usize>, pic: Picture, selection: Range<usize>) -> Change {
        self.replace_selection(range, Some(pic), selection)
    }

    pub fn clear_selection(&mut self, selection: Range<usize>) -> Change {
        self.replace_selection(selection.clone(), None, selection)
    }

    /// As in the editor, replacing a selection empties cells without
    /// joining them. Keep each separator's formatting and link too.
    fn replace_selection(&mut self, range: Range<usize>, picture: Option<Picture>, selection: Range<usize>) -> Change {
        let mut text = String::new();
        let mut runs = Vec::new();
        let step = if let Some(pic) = picture {
            let mut style = self.style_at(range.start);
            style.picture = Some(pic);
            style.link = None;
            text.push(PICTURE);
            runs.push(Run { len: PICTURE.len_utf8(), style });
            "Insert Picture"
        } else {
            "Delete"
        };
        if self.paras[self.paras_in(range.clone())].iter().any(|para| para.row.is_some()) {
            for (i, separator) in self.text[range.clone()].match_indices(['\t', '\n']) {
                let mut style = self.style_at(range.start + i + 1);
                style.picture = None;
                text.push_str(separator);
                runs.push(Run { len: 1, style });
            }
        }
        if text == self.text[range.clone()] && !text.contains(PICTURE) {
            return Change { removed: range.start..range.start, inserted: 0 };
        }
        self.push_undo(range.clone(), text.len(), selection, step, range.clone());
        self.last_edit = None;
        self.typing = None;
        self.splice_runs(range.clone(), &text, runs);
        self.redo.clear();
        self.content_changed();
        Change { removed: range, inserted: text.len() }
    }

    /// The pictures in bytes `range` (a paragraph): each one's character's
    /// place from `range.start`, and the picture.
    pub fn pictures_in(&self, range: Range<usize>) -> Vec<(usize, &Picture)> {
        let mut out = Vec::new();
        let mut i = self.starts.partition_point(|&s| s <= range.start).saturating_sub(1);
        while i < self.runs.len() && self.starts[i] < range.end {
            if let Some(pic) = &self.runs[i].style.picture {
                let (a, b) = (self.starts[i].max(range.start), (self.starts[i] + self.runs[i].len).min(range.end));
                for (k, c) in self.text[a..b].char_indices() {
                    if c == PICTURE {
                        out.push((a + k - range.start, pic));
                    }
                }
            }
            i += 1;
        }
        out
    }

    /// Replace `range` (bytes) with `with`, as one undoable step (Replace).
    pub fn replace(&mut self, range: Range<usize>, with: &str, selection: Range<usize>) -> Change {
        self.replace_all(std::slice::from_ref(&range), with, selection).unwrap_or(Change { removed: range.start..range.start, inserted: 0 })
    }

    /// Replace every range (bytes, in order, not overlapping; `with` each)
    /// and then set the paragraphs bytes `after` (of the text then) touch,
    /// `set` given each one's place among them: one step to undo (a
    /// table's rows made, added or taken away).
    pub fn replace_paras(&mut self, ranges: &[Range<usize>], with: &str, selection: Range<usize>, after: impl Fn(&Doc) -> Range<usize>, set: impl Fn(usize, &mut Para)) -> Option<Change> {
        let change = if ranges.iter().all(|r| r.is_empty()) && with.is_empty() {
            // Only the paragraphs: a step of its own still.
            let at = selection.start;
            self.push_undo(at..at, 0, selection, "Table", at..at);
            self.redo.clear();
            self.content_changed();
            Change { removed: 0..0, inserted: 0 }
        } else {
            self.replace_all(ranges, with, selection)?
        };
        self.last_edit = None;
        let r = self.paras_in(after(self));
        // The step takes in what's set, as it was.
        if let Some(mut top) = self.undo.pop() {
            self.widen_paras(&mut top, r.clone());
            self.undo.push(top);
        }
        for (k, i) in r.enumerate() {
            set(k, &mut self.paras[i]);
        }
        self.plain_paras.set(None);
        Some(change)
    }

    /// The styles of bytes `range` (one paragraph) as the editor's spans,
    /// in `out`. `font` gives the face a style is drawn in; a span with no
    /// colour of its own is in the text's.
    pub fn spans(&self, range: Range<usize>, font: &mut dyn FnMut(&Style) -> Font, out: &mut Vec<Span>) {
        if range.is_empty() {
            // An empty line still needs a height (for the caret).
            out.push(span(0, &self.style_at(range.start), font));
            return;
        }
        let mut i = self.starts.partition_point(|&s| s <= range.start).saturating_sub(1);
        while i < self.runs.len() && self.starts[i] < range.end {
            let (a, b) = (self.starts[i].max(range.start), (self.starts[i] + self.runs[i].len).min(range.end));
            if b > a {
                let style = &self.runs[i].style;
                match &style.picture {
                    // A picture's character as big as the picture (and any
                    // other character in its run as text).
                    Some(pic) => {
                        let text = Style { picture: None, ..style.clone() };
                        for (_, c) in self.text[a..b].char_indices() {
                            if c == PICTURE {
                                out.push(Span { picture: Some((pic.width, pic.height)), ..span(c.len_utf8(), style, font) });
                            } else {
                                out.push(span(c.len_utf8(), &text, font));
                            }
                        }
                    }
                    None => out.push(span(b - a, style, font)),
                }
            }
            i += 1;
        }
    }
}

/// A run's span (`len` bytes) as the editor draws it.
fn span(len: usize, s: &Style, font: &mut dyn FnMut(&Style) -> Font) -> Span {
    Span {
        len,
        font: font(s),
        size: s.size,
        color: s.color.map(|[r, g, b]| Hsla::from(Rgba { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a: 1.0 })),
        underline: s.underline,
        strike: s.strikeout,
        picture: None,
        hidden: false,
        background: None,
    }
}

/// Find `needle` in `hay` from byte `from`: forwards (the first match
/// starting at or after it) or backwards (the last one ending at or before
/// it), wrapping round the end if asked. Byte range of the match.
pub fn find(hay: &str, needle: &str, from: usize, backwards: bool, case: bool, wrap: bool) -> Option<Range<usize>> {
    if needle.is_empty() {
        return None;
    }
    let fold = |c: char| if case { c } else { c.to_lowercase().next().unwrap_or(c) };
    let needle: Vec<char> = needle.chars().map(fold).collect();
    // The match starting at byte `i`, if there is one.
    let at = |i: usize| -> Option<Range<usize>> {
        let mut it = hay[i..].char_indices();
        for n in &needle {
            let (_, c) = it.next()?;
            if fold(c) != *n {
                return None;
            }
        }
        Some(i..it.next().map_or(hay.len(), |(j, _)| i + j))
    };
    let starts: Vec<usize> = hay.char_indices().map(|(i, _)| i).collect();
    let from = from.min(hay.len());
    if backwards {
        let before = starts.iter().rev().filter(|&&i| i < from).find_map(|&i| at(i).filter(|r| r.end <= from));
        before.or_else(|| if wrap { starts.iter().rev().find_map(|&i| at(i)) } else { None })
    } else {
        let after = starts.iter().filter(|&&i| i >= from).find_map(|&i| at(i));
        after.or_else(|| if wrap { starts.iter().find_map(|&i| at(i)) } else { None })
    }
}

/// Every match of `needle`, in order, not overlapping.
pub fn find_all(hay: &str, needle: &str, case: bool) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(r) = find(hay, needle, from, false, case, false) {
        from = r.end;
        out.push(r);
    }
    out
}

// ---- files ----------------------------------------------------------------

mod attributes;
#[cfg(test)]
pub use attributes::testing;

const ATTR_STYLES: &str = "user.olo.styles";
const ATTR_ALIGN: &str = "user.olo.alignment";
const ATTR_WRAP: &str = "user.olo.wrap";
const ATTR_PARAS: &str = "user.olo.paragraphs";
const ATTR_PAGE: &str = "user.olo.page";

/// What a file holds.
pub struct Loaded {
    pub text: String,
    pub utf8_bom: bool,
    pub runs: Option<Vec<Run>>,
    pub paras: Option<Vec<Para>>,
    pub align: Align,
    pub wrap: bool,
    pub page: Option<Page>,
    /// Not UTF-8: read as Latin-1 (saved back as UTF-8).
    pub latin1: bool,
    /// We may not write it.
    pub read_only: bool,
    pub styles_unreadable: bool,
    /// Which file was read (`Identity`), as it was when read.
    pub identity: Option<Identity>,
    /// The name's entry, its links followed (`files::entry`), whatever
    /// its folder is called.
    pub entry: Option<PathBuf>,
    /// It holds styles, paragraph settings or alignment in the old
    /// attributes beside it (an old document, part 4a of the
    /// file-attributes design).
    pub legacy: bool,
    /// Read as Rich Text: whether its mark stands (`olo_richtext::
    /// check_mark`), so the file is one StyledEdit wrote, unchanged
    /// since. One whose mark doesn't is another program's file, or was
    /// changed: opened, it comes in as a copy, and a window that reads
    /// it as its own asks before it replaces it. None: not read as Rich
    /// Text.
    pub marked: Option<bool>,
}

#[derive(Default)]
struct Formatting {
    runs: Option<Vec<Run>>,
    paras: Option<Vec<Para>>,
    align: Align,
    wrap: Option<bool>,
    page: Option<Page>,
}

fn formatting(file: &File) -> io::Result<Formatting> {
    use attributes::get;
    // A malformed page or wrap setting shouldn't hide the document's
    // styles. Keep reporting failures to read the file itself.
    fn optional<T>(setting: io::Result<Option<T>>) -> io::Result<Option<T>> {
        match setting {
            Err(e) if matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) && e.raw_os_error().is_none() => Ok(None),
            other => other,
        }
    }
    let names = attributes::names(file)?;
    Ok(Formatting {
        runs: get(file, &names, ATTR_STYLES)?,
        paras: get(file, &names, ATTR_PARAS)?,
        align: get(file, &names, ATTR_ALIGN)?.unwrap_or_default(),
        wrap: optional(get(file, &names, ATTR_WRAP))?,
        page: optional(get(file, &names, ATTR_PAGE))?,
    })
}

#[cfg(test)]
pub fn styles_unreadable(path: &Path) -> io::Result<bool> {
    styles_seen(path).map(|seen| seen.unreadable)
}

/// What a file holds beside its text, as a window restored with unsaved
/// changes looks at it (`styles_seen`).
#[derive(Debug, Default)]
pub struct Seen {
    /// Its styles are there and can't be read.
    pub unreadable: bool,
    /// It holds styles, paragraph settings or alignment in the old
    /// attributes (an old document; one whose styles can't be read is
    /// taken for one).
    pub legacy: bool,
    /// Which file it is, as it was looked at.
    pub identity: Option<Identity>,
    /// The name's entry, its links followed, as that look found it: the
    /// file whose identity it gives.
    pub entry: Option<PathBuf>,
}

/// What the file at `path` holds beside its text (`Seen`): nothing for a
/// name that holds no plain file. An error that isn't the styles' own:
/// the file couldn't be looked at. The name is looked up once and what
/// that found is opened, as a read does (`load`). On a worker.
pub fn styles_seen(path: &Path) -> io::Result<Seen> {
    let (file, entry) = match open_entry(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(libc::EISDIR | libc::ENXIO)) => return Ok(Seen::default()),
        result => result?,
    };
    let (identity, entry) = (identity_of(&file), Some(entry.path()));
    match formatting(&file) {
        Ok(f) => Ok(Seen { unreadable: false, legacy: f.runs.is_some() || f.paras.is_some() || f.align != Align::Left, identity, entry }),
        Err(e) if e.raw_os_error().is_some() => Err(e),
        Err(_) => Ok(Seen { unreadable: true, legacy: true, identity, entry }),
    }
}

pub const UTF8_BOM: char = '\u{feff}';

/// The UTF-8 signature precedes the editable text. Older style runs
/// counted its three bytes in the first nonempty run.
pub fn take_utf8_bom(text: &mut String, runs: Option<&mut Vec<Run>>) -> bool {
    if !text.starts_with(UTF8_BOM) {
        return false;
    }
    text.remove(0);
    if let Some(runs) = runs
        && let Some(first) = runs.iter_mut().find(|r| r.len != 0)
    {
        match first.len.checked_sub(UTF8_BOM.len_utf8()) {
            Some(len) => first.len = len,
            None => runs.clear(),
        }
    }
    true
}

/// Read a file (on a worker thread). An error keeps its kind: a file
/// that isn't there is a new document, and any other failure is a file
/// that couldn't be opened.
///
/// The name is looked up once (`entry::Entry::open`), and what that
/// lookup found is opened (`Entry::read_file`): the file read, its
/// identity, whether it may be written, the entry a save protects and
/// the folder its pictures are read from all come from that one file. A
/// link put at that entry meanwhile is looked up once more, and refused
/// if it comes again. The name as given still says the format.
pub fn load(path: &Path) -> io::Result<Loaded> {
    let (mut file, entry) = open_entry(path)?;
    // (Which file it is, before it is read: a change while it is read
    // then counts as another file's.)
    let identity = identity_of(&file);
    #[cfg(test)]
    testing::opened(path);
    let place = Place { read_only: !entry.may_write(&file), entry: entry.path() };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // A Rich Text file, as StyledEdit saves one: the document in it.
    if is_rich_text(path) && bytes.starts_with(b"{\\rtf") {
        return load_rich_text(&file, &bytes, identity, place);
    }
    let (mut text, latin1) = match String::from_utf8(bytes) {
        Ok(t) => (t, false),
        Err(e) => (e.into_bytes().iter().map(|&b| b as char).collect(), true),
    };
    let styles = formatting(&file);
    let styles_unreadable = styles.is_err();
    let Formatting { mut runs, paras, align, wrap, page } = styles.unwrap_or_default();
    let legacy = runs.is_some() || paras.is_some() || align != Align::Left;
    let utf8_bom = !latin1 && take_utf8_bom(&mut text, runs.as_mut());
    let wrap = wrap.unwrap_or(true);
    if let Some(runs) = &mut runs {
        crate::pictures::absolute(runs, &place.entry);
    }
    Ok(Loaded {
        text,
        utf8_bom,
        runs: if latin1 { None } else { runs },
        paras: if latin1 { None } else { paras },
        align,
        wrap,
        page,
        latin1,
        read_only: place.read_only,
        styles_unreadable,
        identity,
        entry: Some(place.entry),
        legacy,
        marked: None,
    })
}

/// The entry we read and whether we can write it.
struct Place {
    entry: PathBuf,
    read_only: bool,
}

/// The file `path` leads to, opened (`load`), with its entry, whose
/// folder needs only to be searched. A link at the entry when it is
/// opened sends it to look the name up again, once. A name that leads
/// nowhere is a file that isn't there.
fn open_entry(path: &Path) -> io::Result<(File, crate::entry::Entry)> {
    let mut tries = 2;
    loop {
        let Some(entry) = crate::entry::Entry::open_to_read(path)? else { return Err(io::ErrorKind::NotFound.into()) };
        #[cfg(test)]
        testing::opening(path);
        match entry.read_file() {
            Ok(file) => return Ok((file, entry)),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) && tries > 1 => tries -= 1,
            Err(e) => return Err(e),
        }
    }
}

/// The bytes of the file `path` leads to, read whole as `load` reads
/// them, and the entry they were read from: the file a copy made of them
/// came from, whatever `path` leads to by the time the copy is saved.
pub fn read_through(path: &Path) -> io::Result<(Vec<u8>, PathBuf)> {
    let (mut file, entry) = open_entry(path)?;
    #[cfg(test)]
    testing::opened(path);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok((bytes, entry.path()))
}

/// A Rich Text file (`bytes`, read from `file`) as the document it holds:
/// its text, styles, paragraphs, pictures (kept as files till it is
/// saved), header and footer, and Wrap Lines from beside it. Whether
/// its mark stands is checked on the same bytes.
fn load_rich_text(file: &File, bytes: &[u8], identity: Option<Identity>, place: Place) -> io::Result<Loaded> {
    let marked = olo_richtext::check_mark(bytes, &|| false).is_ok();
    let doc = olo_richtext::read_rtf(bytes).map_err(io::Error::other)?;
    let page = crate::convert::page_of(&doc);
    let (text, runs, paras) = if marked { crate::convert::from_own_rich(doc)? } else { crate::convert::from_rich(doc)? };
    Ok(Loaded {
        text,
        utf8_bom: false,
        runs: Some(runs),
        paras: Some(paras),
        align: Align::Left,
        wrap: wrap_of(file),
        page,
        latin1: false,
        read_only: place.read_only,
        styles_unreadable: false,
        identity,
        entry: Some(place.entry),
        legacy: false,
        marked: Some(marked),
    })
}

/// Whether `path` has a Rich Text file's name: a document saved there is
/// written as Rich Text, and read back as one.
pub fn is_rich_text(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("rtf"))
}

/// Wrap Lines as kept beside `file`: on when it isn't, or can't be read.
fn wrap_of(file: &File) -> bool {
    attributes::names(file).and_then(|names| attributes::get::<bool>(file, &names, ATTR_WRAP)).ok().flatten().unwrap_or(true)
}

/// The styles, paragraph settings and alignment older builds kept beside
/// a document's text, as they wrote them: for the tests, to make the
/// files those builds left (this build never writes them).
#[cfg(test)]
pub fn legacy(path: &Path, text: &str, runs: &[Run], paras: &[Para], align: Align, wrap: bool, page: Option<&Page>) -> io::Result<()> {
    let mut values = Vec::new();
    let plain = runs.len() <= 1 && runs.first().is_none_or(|r| r.style == Style::default());
    if !plain {
        values.push((ATTR_STYLES, serde_json::to_vec(&crate::pictures::settle(runs, path))?));
    }
    if align != Align::Left {
        values.push((ATTR_ALIGN, serde_json::to_vec(&align)?));
    }
    if paras.iter().any(|p| *p != Para::default()) {
        values.push((ATTR_PARAS, serde_json::to_vec(paras)?));
    }
    let Some(entry) = crate::entry::Entry::open(path)? else { return Err(io::ErrorKind::NotFound.into()) };
    let mode = entry.mode()?;
    let mut draft = entry.draft(0o666)?;
    draft.write(text.as_bytes())?;
    attributes::set(draft.file(), &values)?;
    small(draft.file(), wrap, page);
    draft.seal(mode)?;
    entry.put_in_place(draft, &crate::entry::System).map_err(refused)?;
    Ok(())
}

/// Wrap Lines and the header and footer: small attributes, kept where
/// the file system keeps them and never a reason the save fails (FAT32,
/// exFAT and NFSv3 have none). Whether the header and footer were kept
/// (yes when there are none; an empty one, which prints no page number,
/// is one).
fn small(file: &File, wrap: bool, page: Option<&Page>) -> PageKept {
    if !wrap && let Err(error) = attributes::set_raw(file, ATTR_WRAP, b"false") {
        tracing::debug!(%error, "StyledEdit couldn't keep Wrap Lines with the file");
    }
    let Some(page) = page else { return PageKept::Yes };
    let Some(value) = page.small() else { return PageKept::TooLong };
    match attributes::set_raw(file, ATTR_PAGE, &value) {
        Ok(()) => PageKept::Yes,
        Err(error) => {
            tracing::debug!(%error, "StyledEdit couldn't keep the header and footer with the file");
            PageKept::NotHere
        }
    }
}

/// Whether a save kept the header and footer beside its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKept {
    /// Kept, or there are none.
    Yes,
    /// The file system there can't keep them.
    NotHere,
    /// Longer than `PAGE_BYTES` as JSON: kept nowhere beside a file.
    TooLong,
}

/// What a save wrote: which file, where (the name's entry, its links
/// followed), and whether the header and footer are beside it.
#[derive(Debug, Clone, PartialEq)]
pub struct Written {
    pub page: PageKept,
    pub identity: Identity,
    pub entry: PathBuf,
}

/// `bytes` written into `draft`, Wrap Lines and the header and footer
/// beside them (`page` None for a Rich Text file, which holds its own),
/// given `mode` (a replaced file's) and synced: whether the header and
/// footer were kept, and which file the draft is.
pub fn write_draft(draft: &mut crate::entry::Draft<'_>, bytes: &[u8], wrap: bool, page: Option<&Page>, mode: Option<u32>) -> io::Result<(PageKept, Identity)> {
    draft.write(bytes)?;
    let kept = small(draft.file(), wrap, page);
    Ok((kept, draft.seal(mode)?))
}

/// How much a draft that can be stopped writes at a time.
pub const PIECE: usize = 1 << 20;

/// [`write_draft`] for a save that can be stopped (Save All's Stop):
/// written a piece of [`PIECE`] at a time, `stopped` asked between
/// pieces and once more before the sync. None once it says so: nothing
/// is sealed, and the draft, dropped, removes its hidden name.
pub fn write_draft_unless(
    draft: &mut crate::entry::Draft<'_>,
    bytes: &[u8],
    wrap: bool,
    page: Option<&Page>,
    mode: Option<u32>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Option<(PageKept, Identity)>> {
    for piece in bytes.chunks(PIECE) {
        if stopped() {
            return Ok(None);
        }
        draft.write(piece)?;
    }
    let kept = small(draft.file(), wrap, page);
    if stopped() {
        return Ok(None);
    }
    Ok(Some((kept, draft.seal(mode)?)))
}

/// A road refused as an error (a road that checks nothing refuses only
/// when a call fails).
pub fn refused(r: crate::entry::Refused) -> io::Error {
    match r {
        crate::entry::Refused::Failed { error, .. } => error,
        other => io::Error::other(format!("{other:?}")),
    }
}

/// Save and Save All may replace only the file the window read or wrote
/// at this entry. A link can move to a second name for the same file.
/// A missing file can be created, provided the name stays free.
pub fn replacing(entry: &crate::entry::Entry, known: Option<&(Identity, PathBuf)>) -> Result<Option<Identity>, crate::entry::Refused> {
    use crate::entry::{Held, Refused};
    match (entry.look()?, known) {
        (Held::Nothing, _) => Ok(None),
        (Held::File(there), Some((read, at))) if there == *read && entry.path() == *at => {
            // Permission to rename in the folder needn't include permission to edit this file.
            if !entry.writable() {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
            }
            Ok(Some(there))
        }
        _ => Err(Refused::Changed { kept: None }),
    }
}

/// Save Markdown, plain text or code without changing its text or undo history.
pub fn save_text(
    entry: &crate::entry::Entry,
    known: Option<&(Identity, PathBuf)>,
    text: &str,
    wrap: bool,
    page: Option<&Page>,
    calls: &dyn crate::entry::Calls,
    sealed: &mut Option<(PathBuf, Identity)>,
) -> Result<Written, crate::entry::Refused> {
    let replacing = replacing(entry, known)?;
    let mode = entry.mode()?;
    let mut draft = entry.draft(if mode.is_some() { 0o600 } else { 0o666 })?;
    let (kept, identity) = write_draft(&mut draft, text.as_bytes(), wrap, page, mode)?;
    *sealed = Some((draft.path(), identity));
    match replacing {
        None => entry.put_new(draft, calls),
        Some(there) => entry.replace(draft, &there, calls),
    }?;
    Ok(Written { page: kept, identity, entry: entry.path() })
}

#[cfg(test)]
pub fn save(path: &Path, text: &str, wrap: bool, page: Option<&Page>) -> Result<Written, crate::entry::Refused> {
    let entry = crate::entry::Entry::open(path)?.unwrap();
    let known = Identity::at(path)?.map(|id| (id, entry.path()));
    save_text(&entry, known.as_ref(), text, wrap, page, &crate::entry::System, &mut None)
}

/// Read a file's identity as it was read (`Loaded::identity`).
fn identity_of(file: &File) -> Option<Identity> {
    file.metadata().ok().filter(std::fs::Metadata::is_file).map(|m| Identity::of(&m))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styled_folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("probe")).unwrap();
        attributes::set_raw(&file, ATTR_WRAP, b"true").unwrap_or_else(|e| panic!("TMPDIR must keep user attributes ({} returned {e})", dir.path().display()));
        dir
    }

    fn bold() -> Style {
        Style { bold: true, ..Style::default() }
    }

    fn lens(d: &Doc) -> Vec<(usize, bool)> {
        d.runs.iter().map(|r| (r.len, r.style.bold)).collect()
    }

    #[test]
    fn typing_continues_the_style_before() {
        let mut d = Doc::new("hello world".into(), None);
        d.restyle(0..5, 0..0, |s| s.bold = true);
        assert_eq!(lens(&d), [(5, true), (6, false)]);
        d.sync("hello! world", 5..5);
        assert_eq!(lens(&d), [(6, true), (6, false)]);
        d.sync("Xhello! world", 0..0);
        assert_eq!(lens(&d), [(7, true), (6, false)]);
    }

    #[test]
    fn deleting_across_runs() {
        let mut d = Doc::new("abcdef".into(), None);
        d.restyle(2..4, 0..0, |s| s.bold = true);
        assert_eq!(lens(&d), [(2, false), (2, true), (2, false)]);
        d.sync("af", 1..5);
        assert_eq!(lens(&d), [(2, false)]);
        assert_eq!(d.text(), "af");
    }

    #[test]
    fn pending_style_for_typing() {
        let mut d = Doc::new("ab".into(), None);
        d.restyle(1..1, 1..1, |s| s.bold = true);
        d.sync("aXb", 1..1);
        assert_eq!(lens(&d), [(1, false), (1, true), (1, false)]);
        // It sticks for the next character too (typing continues it).
        d.sync("aXYb", 2..2);
        assert_eq!(lens(&d), [(1, false), (2, true), (1, false)]);
    }

    #[test]
    fn multibyte_edits() {
        let mut d = Doc::new("héllo".into(), None);
        d.restyle(0..3, 0..0, |s| s.bold = true);
        d.sync("hèllo", 1..2);
        assert_eq!(d.text(), "hèllo");
        assert_eq!(d.runs.iter().map(|r| r.len).sum::<usize>(), "hèllo".len());
        d.sync("h€llo", 1..2);
        assert_eq!(d.runs.iter().map(|r| r.len).sum::<usize>(), "h€llo".len());
    }

    #[test]
    fn undo_redo_and_coalescing() {
        let mut d = Doc::new(String::new(), None);
        for (i, t) in ["h", "he", "hel", "hell", "hello"].iter().enumerate() {
            d.sync(t, i..i);
        }
        d.sync("hello ", 5..5);
        d.sync("hello w", 6..6);
        // "hello" was one step; the space and "w" are more.
        d.undo(7..7);
        d.undo(6..6);
        assert_eq!(d.text(), "hello");
        d.undo(5..5);
        assert_eq!(d.text(), "");
        assert!(d.undo_name().is_none());
        d.redo(0..0);
        assert_eq!(d.text(), "hello");
        d.restyle(0..5, 0..5, |s| *s = bold());
        d.undo(0..5);
        assert_eq!(lens(&d), [(5, false)]);
        d.redo(0..5);
        assert_eq!(lens(&d), [(5, true)]);
    }

    #[test]
    fn the_saved_revision_includes_styles_even_when_the_text_never_changes() {
        let mut d = Doc::new("Notes".to_owned(), None);
        d.restyle(0..5, 0..5, |s| s.bold = true);
        d.saved_revision = Some(d.revision_for_save());
        d.undo(0..5).unwrap();
        assert!(d.edited() && !d.style_at(0).bold);
        let before = d.generation;
        d.redo(0..5).unwrap();
        assert!(!d.edited() && d.style_at(0).bold);
        assert!(d.generation > before, "a late reply must still see a newer document");

        d.undo(0..5).unwrap();
        d.restyle(0..5, 0..5, |s| s.italic = true);
        assert!(d.edited() && d.redo_name().is_none(), "a new branch at the saved depth has different styles");
    }

    /// Each step named: typing, a command's own (Bold), a deletion; the
    /// names going back and forth with Undo and Redo, and a name given
    /// for one step only.
    #[test]
    fn steps_are_named() {
        let mut d = Doc::new(String::new(), None);
        d.edit(0..0, "h", 0..0);
        d.edit(1..1, "i", 1..1);
        assert_eq!(d.undo_name(), Some("Typing"));
        d.name_next(Some("Bold"));
        d.restyle(0..2, 0..2, |s| *s = bold());
        d.name_next(None);
        assert_eq!(d.undo_name(), Some("Bold"));
        d.edit(1..2, "", 2..2);
        assert_eq!(d.undo_name(), Some("Delete"));
        d.undo(1..1);
        assert_eq!((d.undo_name(), d.redo_name()), (Some("Bold"), Some("Delete")));
        d.undo(2..2);
        assert_eq!((d.undo_name(), d.redo_name()), (Some("Typing"), Some("Bold")));
        d.redo(2..2);
        assert_eq!(d.redo_name(), Some("Delete"));
        d.edit(2..2, "!", 2..2);
        assert_eq!(d.undo_name(), Some("Typing"), "a name given once, not kept");
    }

    #[test]
    fn undo_keeps_just_what_changed() {
        let mut d = Doc::new("one two".into(), None);
        d.edit(7..7, "s", 7..7);
        d.edit(8..8, "x", 8..8);
        // Backspacing over both: a step of its own.
        d.edit(8..9, "", 9..9);
        d.edit(7..8, "", 8..8);
        assert_eq!(d.text(), "one two");
        d.undo(7..7);
        assert_eq!(d.text(), "one twosx");
        d.undo(9..9);
        assert_eq!(d.text(), "one two");
        d.redo(7..7);
        assert_eq!(d.text(), "one twosx");
        // Forward deletes run together too, and say what they put back.
        let mut d = Doc::new("abcdef".into(), None);
        d.edit(2..3, "", 2..2);
        d.edit(2..3, "", 2..2);
        assert_eq!(d.text(), "abef");
        let (sel, change) = d.undo(2..2).unwrap();
        assert_eq!((d.text(), sel, change), ("abcdef", 2..2, Change { removed: 2..2, inserted: 2 }));
        // Typing over a selection undoes in one step, selection and all.
        let mut d = Doc::new("one two".into(), None);
        d.edit(4..7, "a", 4..7);
        d.edit(5..5, "b", 5..5);
        assert_eq!(d.text(), "one ab");
        let (sel, _) = d.undo(6..6).unwrap();
        assert_eq!((d.text(), sel), ("one two", 4..7));
    }

    /// Every kind of step, in a long styled document: undone and done
    /// again to the byte, styles and paragraphs too, and none keeping
    /// more of them than it touched.
    #[test]
    fn undo_keeps_just_the_styles_and_paragraphs_a_step_changed() {
        let line = "a line of text\n";
        let mut d = Doc::new(line.repeat(2000) + "end", None);
        let at = |i: usize| i * line.len();
        type Snap = (String, Vec<Run>, Vec<Para>);
        let snap = |d: &Doc| -> Snap { (d.text().to_owned(), d.runs().to_vec(), d.paras().to_vec()) };
        let mut snaps = vec![snap(&d)];
        d.restyle(at(3) + 2..at(3) + 6, 0..0, |s| s.bold = true);
        snaps.push(snap(&d));
        d.set_kind(at(5)..at(5), 0..0, Kind::Heading1);
        snaps.push(snap(&d));
        d.set_paras(at(10)..at(12), 0..0, |p| {
            p.list = List::Bullet;
            p.level = 1;
        });
        snaps.push(snap(&d));
        // Typing in the heading, a space, a new paragraph after it.
        let h = at(5) + 6;
        d.edit(h..h, "x", h..h);
        d.edit(h + 1..h + 1, "y", h + 1..h + 1);
        snaps.push(snap(&d));
        d.edit(h + 2..h + 2, " ", h + 2..h + 2);
        snaps.push(snap(&d));
        let e = d.para_range(5).end;
        d.edit(e..e, "\n", e..e);
        snaps.push(snap(&d));
        // Backspacing into the list's first paragraph, then on (one step).
        let b = d.para_range(11).start;
        d.edit(b - 1..b, "", b..b);
        d.edit(b - 2..b - 1, "", b - 1..b - 1);
        snaps.push(snap(&d));
        d.move_text(at(3)..at(3) + 8, at(40), 0..0);
        snaps.push(snap(&d));
        let lines: Vec<Range<usize>> = find_all(d.text(), "line", true).into_iter().skip(400).take(30).collect();
        d.replace_all(&lines, "row\nof", 0..0);
        snaps.push(snap(&d));
        let r = d.para_range(700);
        d.replace_paras(&[r.start..r.start], "", r.clone(), |d| d.para_range(700).start..d.para_range(703).end, |_, p| p.level = 2);
        snaps.push(snap(&d));
        d.insert_picture(at(900)..at(900) + 1, Picture { path: "a.png".into(), width: 10.0, height: 10.0, alt: String::new() }, 0..0);
        snaps.push(snap(&d));
        for (k, step) in d.undo.iter().enumerate() {
            assert!(step.runs.was.len() <= 8 && step.paras.was.len() <= 60, "step {k} ({}) keeps {} runs, {} paragraphs", step.name, step.runs.was.len(), step.paras.was.len());
        }
        assert_eq!(d.undo.len(), snaps.len() - 1);
        for k in (0..snaps.len() - 1).rev() {
            d.undo(0..0).unwrap();
            assert!(snap(&d) == snaps[k], "undone to step {k}");
            assert_eq!(d.para_starts.len(), d.paras.len());
        }
        for k in 1..snaps.len() {
            d.redo(0..0).unwrap();
            assert!(snap(&d) == snaps[k], "done again to step {k}");
        }
        assert!(!d.is_plain());
    }

    #[test]
    fn is_plain_follows_the_paragraphs() {
        let mut d = Doc::new("one\ntwo\nthree".into(), None);
        assert!(d.is_plain());
        d.edit(3..3, "\n", 3..3);
        assert!(d.is_plain());
        d.set_kind(0..0, 0..0, Kind::Quote);
        assert!(!d.is_plain());
        // Typing doesn't make it plain; taking away the quote does.
        d.edit(1..1, "x", 1..1);
        assert!(!d.is_plain());
        d.undo(0..0);
        d.undo(0..0);
        assert!(d.is_plain());
        d.set_paras(0..0, 0..0, |p| p.level = 1);
        assert!(!d.is_plain());
        // Joining the set paragraph into the one before it (its setting
        // goes with it): plain again.
        d.set_paras(0..0, 0..0, |p| p.level = 0);
        d.set_paras(5..5, 0..0, |p| p.level = 1);
        assert!(!d.is_plain());
        d.edit(4..5, "", 5..5);
        assert!(d.is_plain());
    }

    #[test]
    fn paste_keeps_copied_styles() {
        let mut d = Doc::new("ab cd".into(), None);
        d.restyle(0..2, 0..0, |s| s.bold = true);
        d.copied(0..3);
        d.sync("ab cdab ", 5..5);
        assert_eq!(lens(&d), [(2, true), (3, false), (2, true), (1, false)]);
    }

    #[test]
    fn moving_keeps_styles() {
        let mut d = Doc::new("ab cd ef".into(), None);
        d.restyle(0..2, 0..0, |s| s.bold = true);
        assert_eq!(d.move_text(0..3, 8, 0..3), 5..8);
        assert_eq!(d.text(), "cd efab ");
        assert_eq!(lens(&d), [(5, false), (2, true), (1, false)]);
        d.undo(5..8);
        assert_eq!(d.text(), "ab cd ef");
    }

    #[test]
    fn mismatched_styles_are_dropped() {
        let runs = vec![Run { len: 99, style: bold() }];
        let d = Doc::new("short".into(), Some(runs));
        assert_eq!(lens(&d), [(5, false)]);
    }

    #[test]
    fn replacing_takes_the_replaced_style() {
        let mut d = Doc::new("ab cd".into(), None);
        d.restyle(3..5, 0..0, |s| s.bold = true);
        d.sync("ab X", 3..5);
        assert_eq!(lens(&d), [(3, false), (1, true)]);
    }

    #[test]
    fn replace_all_keeps_styles_between() {
        let mut d = Doc::new("cat dog cat".into(), None);
        d.restyle(4..7, 0..0, |s| s.bold = true);
        let ranges = find_all(d.text(), "CAT", false);
        assert_eq!(ranges, [0..3, 8..11]);
        d.replace_all(&ranges, "mouse", 0..0);
        assert_eq!(d.text(), "mouse dog mouse");
        assert_eq!(lens(&d), [(6, false), (3, true), (6, false)]);
        d.undo(0..0);
        assert_eq!(d.text(), "cat dog cat");
    }

    #[test]
    fn finding() {
        let t = "Straße café CAFÉ";
        assert_eq!(find(t, "café", 0, false, true, false), Some(8..13));
        assert_eq!(find(t, "café", 9, false, false, false), Some(14..19));
        assert_eq!(find(t, "café", 9, false, true, false), None);
        assert_eq!(find(t, "café", 9, false, true, true), Some(8..13));
        assert_eq!(find(t, "café", 19, true, false, false), Some(14..19));
        assert_eq!(find(t, "café", 14, true, false, false), Some(8..13));
        assert_eq!(find(t, "ß", 0, false, true, false), Some(4..6));
    }

    #[test]
    fn long_styled_documents_open_whole_or_warn_and_keep_the_text() {
        let scratch = styled_folder();
        let dir = scratch.path();
        let path = dir.join("page.txt");
        for count in [200, 4_000] {
            let mut runs = (0..count).map(|i| Run { len: 1, style: if i % 2 == 0 { bold() } else { Style::default() } }).collect::<Vec<_>>();
            let text = "x".repeat(count);
            legacy(&path, &text, &runs, &[], Align::Center, true, None).unwrap();
            let loaded = load(&path).unwrap();
            assert_eq!(loaded.text, text);
            assert_eq!(loaded.runs.as_deref().map(<[Run]>::len), Some(count));
            assert!(loaded.runs.unwrap() == runs);

            if count != 4000 {
                continue;
            }
            let file = File::open(&path).unwrap();
            assert!(attributes::raw(&file, ATTR_ALIGN).unwrap().unwrap().starts_with(b"OSZ"));
            let mut first = attributes::raw(&file, ATTR_STYLES).unwrap().unwrap();
            for offset in [12, 3, 0] {
                first[offset] ^= 1;
                attributes::set_raw(&file, ATTR_STYLES, &first).unwrap();
                let damaged = load(&path).unwrap();
                assert!(styles_unreadable(&path).unwrap());
                assert_eq!(damaged.text, text);
                assert!(damaged.styles_unreadable && damaged.runs.is_none());
                assert_eq!(damaged.align, Align::Left);
                first[offset] ^= 1;
            }

            for (i, run) in runs.iter_mut().enumerate() {
                run.style.link = Some(format!("https://example.org/{:x}", i.wrapping_mul(2654435761)));
            }
            let result = legacy(&path, &text, &runs, &[], Align::Left, true, None);
            if let Err(error) = result {
                assert!(attributes::style_error(&error));
                assert!(load(&path).unwrap().styles_unreadable);
            } else {
                assert!(load(&path).unwrap().runs.unwrap() == runs);
                let copy = dir.join("copy.txt");
                std::fs::write(&copy, &text).unwrap();
                let first = attributes::raw(&File::open(&path).unwrap(), ATTR_STYLES).unwrap().unwrap();
                attributes::set_raw(&File::open(&copy).unwrap(), ATTR_STYLES, &first).unwrap();
                let partial = load(&copy).unwrap();
                assert_eq!(partial.text, text);
                assert!(partial.styles_unreadable && partial.runs.is_none());
            }
        }
    }

    /// A draft an older build left beside the file (its draft name) is
    /// neither taken for the save's nor removed by it, and gives the file
    /// none of its styles.
    #[test]
    fn a_leftover_draft_does_not_block_a_save_or_supply_old_styles() {
        let dir = styled_folder();
        let path = dir.path().join("page.txt");
        let draft = File::create(dir.path().join(".page.txt.saving")).unwrap();
        attributes::set_raw(&draft, "user.olo.styles.1", b"left over").unwrap();
        save(&path, "plain", true, None).unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(attributes::raw(&file, "user.olo.styles.1").unwrap(), None);
        assert_eq!(load(&path).unwrap().text, "plain");
        assert_eq!(attributes::raw(&draft, "user.olo.styles.1").unwrap().unwrap(), b"left over");
    }

    #[test]
    fn a_later_part_alone_still_warns() {
        let dir = styled_folder();
        let path = dir.path().join("page.txt");
        std::fs::write(&path, "whole").unwrap();
        let file = File::open(&path).unwrap();
        attributes::set_raw(&file, "user.olo.styles.2", b"part").unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.text, "whole");
        assert!(loaded.styles_unreadable);
    }

    #[test]
    fn a_document_that_fits_keeps_the_old_format() {
        let dir = styled_folder();
        let path = dir.path().join("page.txt");
        let runs = (0..7).map(|i| Run { len: 1, style: if i % 2 == 0 { bold() } else { Style::default() } }).collect::<Vec<_>>();
        legacy(&path, "example", &runs, &[], Align::Left, true, None).unwrap();
        let file = File::open(&path).unwrap();
        let json = attributes::raw(&file, ATTR_STYLES).unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<Vec<Run>>(&json).unwrap(), runs);
        testing::damage_styles(&path);
        assert!(load(&path).unwrap().styles_unreadable);
    }

    #[test]
    fn a_write_only_document_cannot_be_cleared_for_saving_on_restore() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = styled_folder();
        let path = dir.path().join("note.txt");
        assert!(!styles_unreadable(&path).unwrap());
        let file = File::create_new(&path).unwrap();
        attributes::set_raw(&file, ATTR_STYLES, b"OSZ").unwrap();
        assert!(styles_unreadable(&path).unwrap());
        file.set_permissions(std::fs::Permissions::from_mode(0o200)).unwrap();
        if file.metadata().unwrap().uid() != 0 {
            assert_eq!(styles_unreadable(&path).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
    }

    /// A styled document opened through a link from another folder
    /// finds its pictures beside the file itself, also when the file's own
    /// name isn't UTF-8: before, it looked beside the link and showed empty
    /// boxes, or another picture of that name there.
    #[test]
    fn a_document_reached_through_a_link_finds_its_pictures() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = styled_folder();
        let (real, elsewhere) = (scratch.path().join("real"), scratch.path().join("elsewhere"));
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let picture = real.join("printer.png");
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png"), &picture).unwrap();
        let style = Style { picture: Some(Picture { path: picture.clone(), width: 48.0, height: 48.0, alt: String::new() }), ..Style::default() };
        let path = real.join("note.txt");
        legacy(&path, "\u{FFFC}", &[Run { len: 3, style: style.clone() }], &[], Align::Left, true, None).unwrap();
        let link = elsewhere.join("note.txt");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let shown = load(&link).unwrap().runs.unwrap()[0].style.picture.clone().unwrap().path;
        assert_eq!(Path::new(&shown), picture.canonicalize().unwrap());
        // A link to a file whose own name isn't UTF-8, in a folder whose
        // name is, with another picture of that name beside the link.
        let target = real.join(std::ffi::OsStr::from_bytes(b"Caf\xe9.txt"));
        legacy(&target, "\u{FFFC}", &[Run { len: 3, style }], &[], Align::Left, true, None).unwrap();
        let links = scratch.path().join("links");
        std::fs::create_dir_all(&links).unwrap();
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        std::fs::write(links.join("printer.png"), other.into_inner()).unwrap();
        let link = links.join("note.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let shown = load(&link).unwrap().runs.unwrap()[0].style.picture.clone().unwrap().path;
        assert_eq!(Path::new(&shown), picture.canonicalize().unwrap(), "the picture beside the link taken for the document’s");
    }

    /// A read takes what it reads, the file's identity and the entry a
    /// save protects from one lookup of the name. A link removed between
    /// the lookup and the open leaves the read on the file it led to
    /// (before, the entry came from a second lookup after the read, and
    /// named the link's own place). A link put at that file meanwhile
    /// sends the read to look again, and it reads where the name leads
    /// now. A pipe put there is refused, never waited on.
    #[test]
    fn a_read_takes_everything_from_the_one_file_it_opened() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = styled_folder();
        let dir = scratch.path().canonicalize().unwrap();
        let bold = Style { bold: true, ..Style::default() };
        let made = |name: &str, text: &str| {
            let target = dir.join(name);
            legacy(&target, text, &[Run { len: text.len(), style: bold.clone() }], &[], Align::Left, true, None).unwrap();
            let link = dir.join(format!("Link to {name}"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            (target, link)
        };
        // The link removed meanwhile.
        let (target, link) = made("Note.txt", "Target");
        let gone = link.clone();
        testing::when_opening(&link, move || std::fs::remove_file(&gone).unwrap());
        let l = load(&link).unwrap();
        assert_eq!((l.text.as_str(), l.entry.as_deref(), l.identity, l.legacy), ("Target", Some(target.as_path()), Identity::at(&target).unwrap(), true));
        // The file it led to made a link meanwhile.
        let (second, link) = made("Second.txt", "Second");
        let elsewhere = dir.join("Elsewhere.txt");
        std::fs::write(&elsewhere, "Elsewhere").unwrap();
        let (from, to) = (second.clone(), elsewhere.clone());
        testing::when_opening(&link, move || {
            std::fs::remove_file(&from).unwrap();
            std::os::unix::fs::symlink(&to, &from).unwrap();
        });
        let l = load(&link).unwrap();
        assert_eq!((l.text.as_str(), l.entry.as_deref(), l.identity, l.legacy), ("Elsewhere", Some(elsewhere.as_path()), Identity::at(&elsewhere).unwrap(), false));
        // A pipe put there.
        let (third, link) = made("Third.txt", "Third");
        testing::when_opening(&link, move || {
            std::fs::remove_file(&third).unwrap();
            let c = std::ffi::CString::new(third.as_os_str().as_bytes()).unwrap();
            // SAFETY: a C string, alive for the call.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(load(&link).map(|_| ()).map_err(|e| e.kind())));
        let read = rx.recv_timeout(std::time::Duration::from_secs(75)).expect("hit the hang guard: the read waited on the pipe");
        assert!(matches!(read, Err(kind) if kind != io::ErrorKind::NotFound), "{read:?}");
    }

    /// A read needs only to search the file's folder, as opening a file
    /// by its name does: a folder that can be searched and not listed
    /// gives the text and its styles. Whether the file may be written is
    /// asked of the file opened: a file put at the name meanwhile that
    /// may be written leaves the read-only one read-only. Before, such a
    /// folder couldn't be opened, and the name was asked.
    #[test]
    fn a_read_needs_only_a_folder_it_can_search_and_asks_the_file_it_opened() {
        use std::os::unix::fs::PermissionsExt as _;
        // (Permissions mean nothing to root.)
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let scratch = styled_folder();
        let dir = scratch.path().canonicalize().unwrap();
        let shut = dir.join("Shut");
        std::fs::create_dir(&shut).unwrap();
        let bold = Style { bold: true, ..Style::default() };
        let path = shut.join("Notes.txt");
        legacy(&path, "Notes", &[Run { len: 5, style: bold.clone() }], &[], Align::Left, true, None).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o111)).unwrap();
        let read = load(&path);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        let l = read.unwrap();
        assert_eq!((l.text.as_str(), l.runs.map(|r| r[0].style.bold)), ("Notes", Some(true)));
        let fixed = dir.join("Fixed.txt");
        std::fs::write(&fixed, "fixed").unwrap();
        std::fs::set_permissions(&fixed, std::fs::Permissions::from_mode(0o444)).unwrap();
        let (open, new) = (fixed.clone(), dir.join("Open.txt"));
        testing::when_opened(&fixed, move || {
            std::fs::write(&new, "open").unwrap();
            std::fs::rename(&new, &open).unwrap();
        });
        let l = load(&fixed).unwrap();
        assert_eq!((l.text.as_str(), l.read_only), ("fixed", true), "the read-only file read was taken for the one put there after");
    }

    /// A document opened directly or through a link must use the
    /// picture in its own folder, even if the name isn't UTF-8.
    #[test]
    fn a_document_through_a_link_into_a_folder_named_beyond_utf8_keeps_its_picture() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = styled_folder();
        let folder = scratch.path().join(std::ffi::OsStr::from_bytes(b"Caf\xe9"));
        // (Where that name leads read as UTF-8, with another picture there.)
        let misread = scratch.path().join("Caf\u{FFFD}");
        let printer = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png")).unwrap();
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        for (dir, picture) in [(&folder, printer.clone()), (&misread, other.into_inner())] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("printer.png"), picture).unwrap();
        }
        let style = Style { picture: Some(Picture { path: "printer.png".into(), width: 48.0, height: 48.0, alt: String::new() }), ..Style::default() };
        legacy(&folder.join("note.txt"), "\u{FFFC}", &[Run { len: 3, style }], &[], Align::Left, true, None).unwrap();
        let reports = scratch.path().join("Reports");
        std::os::unix::fs::symlink(&folder, &reports).unwrap();
        for dir in [&reports, &folder] {
            let runs = load(&dir.join("note.txt")).unwrap().runs.unwrap();
            let snapshot = serde_json::to_vec(&runs).unwrap();
            let restored: Vec<Run> = serde_json::from_slice(&snapshot).unwrap();
            let shown = PathBuf::from(&restored[0].style.picture.as_ref().unwrap().path);
            assert_eq!(std::fs::read(&shown).unwrap(), printer, "another file taken for its picture: {shown:?}");
            assert!(crate::pictures::decode_sized(&shown).is_ok(), "its picture doesn’t draw");
        }
    }

    #[test]
    fn files_round_trip() {
        let scratch = styled_folder();
        let dir = scratch.path();
        let path = dir.join("note.txt");
        let mut d = Doc::new("Hello, world".into(), None);
        d.restyle(0..5, 0..0, |s| {
            s.bold = true;
            s.color = Some([200, 0, 0]);
        });
        let page = Page { header: [String::new(), "Notes".into(), String::new()], footer: [String::new(), String::new(), "{page} of {pages}".into()] };
        legacy(&path, d.text(), d.runs(), d.paras(), Align::Center, false, Some(&page)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "Hello, world");
        let l = load(&path).unwrap();
        assert_eq!(l.text, "Hello, world");
        assert_eq!(l.runs.unwrap(), d.runs);
        assert_eq!(l.align, Align::Center);
        assert!(!l.wrap);
        assert_eq!(l.page, Some(page.clone()));
        // Saved now, the file holds its text with the small settings
        // beside it, and none of the styles its older build stored.
        save(&path, "Hello, world", false, Some(&page)).unwrap();
        let file = File::open(&path).unwrap();
        for name in [ATTR_STYLES, ATTR_ALIGN] {
            assert_eq!(attributes::raw(&file, name).unwrap(), None, "{name} still beside the file");
        }
        let l = load(&path).unwrap();
        assert!(l.runs.is_none() && l.align == Align::Left && !l.wrap);
        assert_eq!(l.page, Some(page));
        std::fs::write(&path, [b'c', b'a', b'f', 0xE9]).unwrap();
        let l = load(&path).unwrap();
        assert_eq!(l.text, "café");
        assert!(l.latin1);

        let mut d = Doc::new("\u{feff}été".into(), None);
        d.restyle(0.."\u{feff}é".len(), 0..0, |s| s.bold = true);
        legacy(&path, d.text(), d.runs(), d.paras(), Align::Left, true, None).unwrap();
        let l = load(&path).unwrap();
        let d = Doc::new(l.text, l.runs);
        assert_eq!(d.text(), "été");
        assert!(d.style_at(2).bold && !d.style_at(3).bold);
    }

    /// The biggest header and footer a person can type (each of the six
    /// parts held to `PAGE_PART` characters, control characters dropped:
    /// the widest characters, or those JSON writes twice) are kept beside
    /// the file, in well under the roughly 4 KiB ext4 gives a file's
    /// attributes, with room left for Wrap Lines. An older document's
    /// part longer than a field takes is kept whole while the whole fits
    /// that bound; past it, the text is saved and nothing beside it.
    #[test]
    fn the_biggest_header_and_footer_fit_beside_a_file() {
        let scratch = styled_folder();
        let path = scratch.path().join("note.txt");
        for c in ['😀', '"', '\\'] {
            let part: String = std::iter::repeat_n(c, PAGE_PART).collect();
            let page = Page { header: [part.clone(), part.clone(), part.clone()], footer: [part.clone(), part.clone(), part] };
            assert!(page.small().is_some_and(|v| v.len() < 3 * 1024), "{c}");
            assert_eq!(save(&path, "x", false, Some(&page)).unwrap().page, PageKept::Yes, "{c}");
            let l = load(&path).unwrap();
            assert_eq!((l.page, l.wrap), (Some(page), false), "{c}");
        }
        let long = Page { header: [String::new(), "a".repeat(130), String::new()], ..Page::default() };
        assert_eq!(save(&path, "x", true, Some(&long)).unwrap().page, PageKept::Yes);
        assert_eq!(load(&path).unwrap().page, Some(long));
        // (The biggest that fits, one character longer.)
        let over = Page { header: std::array::from_fn(|i| "😀".repeat(PAGE_PART + usize::from(i == 1))), footer: std::array::from_fn(|_| "😀".repeat(PAGE_PART)) };
        assert_eq!(save(&path, "words", true, Some(&over)).unwrap().page, PageKept::TooLong);
        let l = load(&path).unwrap();
        assert_eq!((l.text.as_str(), l.page), ("words", None));
    }

    #[test]
    fn styles_saved_before_the_rename_are_read() {
        let scratch = styled_folder();
        let dir = scratch.path();
        let path = dir.join("old.txt");
        std::fs::write(&path, "x").unwrap();
        let file = File::open(&path).unwrap();
        attributes::set_raw(&file, "user.tabula.alignment", br#""Center""#).unwrap();
        attributes::set_raw(
            &file,
            ATTR_STYLES,
            br#"[{"len":1,"style":{"family":"","size":12.0,"bold":true,"italic":false,"underline":false,"strikeout":false,"color":null,"link":null,"picture":null}}]"#,
        )
        .unwrap();
        attributes::set_raw(&file, ATTR_PAGE, br#"{"header":"bad"}"#).unwrap();
        attributes::set_raw(&file, ATTR_WRAP, b"").unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.align, Align::Center);
        assert!(loaded.page.is_none() && loaded.wrap && !loaded.styles_unreadable);
        assert_eq!(loaded.runs.unwrap(), [Run { len: 1, style: bold() }]);
        // Optional settings can be truncated independently of the styles.
        attributes::set_raw(&file, ATTR_PAGE, b"{").unwrap();
        attributes::set_raw(&file, ATTR_WRAP, b"false").unwrap();
        let loaded = load(&path).unwrap();
        assert!(!loaded.wrap && loaded.page.is_none() && !loaded.styles_unreadable);
        assert_eq!(loaded.runs.unwrap(), [Run { len: 1, style: bold() }]);
        attributes::set_raw(&file, ATTR_PAGE, &serde_json::to_vec(&Page::default()).unwrap()).unwrap();
        attributes::set_raw(&file, ATTR_WRAP, b"broken").unwrap();
        let loaded = load(&path).unwrap();
        assert!(loaded.wrap && loaded.page.is_some() && !loaded.styles_unreadable);
        assert_eq!(loaded.align, Align::Center);
        assert!(!styles_seen(&path).unwrap().unreadable);
    }

    fn kinds(d: &Doc) -> Vec<Kind> {
        d.paras().iter().map(|p| p.kind).collect()
    }

    #[test]
    fn paragraphs_follow_the_text() {
        let mut d = Doc::new("Title\nbody".into(), None);
        d.set_kind(0..0, 0..0, Kind::Heading1);
        assert_eq!(kinds(&d), [Kind::Heading1, Kind::Body]);
        assert!(d.runs()[0].style.bold && d.runs()[0].style.size == 22.0);
        // Return at a heading's end: body text after it.
        d.sync("Title\n\nbody", 5..5);
        assert_eq!(kinds(&d), [Kind::Heading1, Kind::Body, Kind::Body]);
        // In its middle: both halves stay headings.
        d.sync("Ti\ntle\n\nbody", 2..2);
        assert_eq!(kinds(&d), [Kind::Heading1, Kind::Heading1, Kind::Body, Kind::Body]);
        // Joining paragraphs keeps the first's setting.
        d.sync("Title\n\nbody", 3..3);
        assert_eq!(kinds(&d), [Kind::Heading1, Kind::Body, Kind::Body]);
        assert_eq!((d.para_range(0), d.para_range(1), d.para_range(2)), (0..5, 6..6, 7..11));
        // Undo brings the paragraphs back with the text.
        d.undo(0..0);
        assert_eq!(kinds(&d), [Kind::Heading1, Kind::Heading1, Kind::Body, Kind::Body]);
        assert_eq!(d.para_range(1), 3..6);
    }

    #[test]
    fn lists_number_and_nest() {
        let mut d = Doc::new("a\nb\nsub\nc\nafter".into(), None);
        d.set_paras(0..8, 0..0, |p| p.list = List::Number);
        d.set_paras(4..5, 0..0, |p| p.level = 1);
        assert_eq!([d.number(0), d.number(1), d.number(2), d.number(3)], [1, 2, 1, 3]);
        assert_eq!(d.format(2, Align::Left).marker.as_deref(), Some("1."));
        assert_eq!(d.format(4, Align::Left).marker, None);
        // A new item from Return (at the end of the last) is in the list.
        d.edit(9..9, "\n", 9..9);
        d.edit(10..10, "d", 10..10);
        assert_eq!(d.text(), "a\nb\nsub\nc\nd\nafter");
        assert_eq!(d.paras()[4].list, List::Number);
        assert_eq!(d.number(4), 4);
        let f = d.format(2, Align::Left);
        assert_eq!(f.left, INDENT + MARKER_ROOM);
    }

    #[test]
    fn paragraphs_saved_and_loaded() {
        let scratch = styled_folder();
        let dir = scratch.path();
        let path = dir.join("p.txt");
        let mut d = Doc::new("Head\nitem".into(), None);
        d.set_kind(0..0, 0..0, Kind::Title);
        d.set_paras(5..5, 0..0, |p| p.list = List::Bullet);
        legacy(&path, d.text(), d.runs(), d.paras(), Align::Left, true, None).unwrap();
        let l = load(&path).unwrap();
        let back = Doc::with_paras(l.text, l.runs, l.paras);
        assert_eq!(back.paras(), d.paras());
        // Edited elsewhere (a paragraph more): the setting no longer fits.
        let other = Doc::with_paras("one\ntwo\nthree".into(), None, Some(d.paras().to_vec()));
        assert!(other.paras().iter().all(|p| *p == Para::default()));
    }
}

#[cfg(test)]
mod timing {
    use super::*;

    #[test]
    fn typing_in_a_long_document_is_quick() {
        let line = "    let x = foo(bar, baz); // a comment that goes on\n";
        let text = line.repeat(100_000);
        let mut d = Doc::new(text, None);
        d.keep_edits(true);
        let mid = d.text().len() / 2;
        let t = std::time::Instant::now();
        d.edit(mid..mid, "a", mid..mid);
        let first = t.elapsed();
        let t = std::time::Instant::now();
        d.edit(mid + 1..mid + 1, "b", mid + 1..mid + 1);
        let next = t.elapsed();
        eprintln!("first key {first:?}, next {next:?}");
        // Undone and done again, text alone.
        d.edit(mid..mid, "line\nbreak\n", mid..mid);
        let n = d.paras().len();
        d.undo(mid..mid);
        assert_eq!(d.paras().len(), n - 2);
        d.redo(mid..mid);
        assert_eq!(d.paras().len(), n);
        assert!(d.text().contains("line\nbreak\n"));
        // A step taken as text alone, undone once styled again.
        d.edit(0..0, "a\nb\n", 0..0);
        d.keep_edits(false);
        d.undo(0..0);
        assert_eq!(d.paras().len(), d.text().split('\n').count());
        d.redo(0..0);
        assert_eq!(d.paras().len(), d.text().split('\n').count());
    }
}

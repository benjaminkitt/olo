//! StyledEdit: BeOS's text editor. Plain text files with fonts, sizes,
//! colours and styles kept beside the text in attributes (doc.rs), so
//! other programs still see plain text. One window per document; Find and
//! Replace windows as in Haiku; unsaved work survives a reload. On Olo's
//! kit: the document in the kit's editor (`olo_kit::editor`), its
//! paragraphs' indents and tabs on the kit's ruler.
//!
//! A file's kind sets how it's shown ([`Mode`]): source code (by its name
//! or `#!` line) in the kit's code view (`olo_kit::code`: coloured by its
//! language, line numbers), Markdown as it looks or as its source
//! (markdown.rs), anything else as a styled document.

mod convert;
mod doc;
mod fonts;
mod markdown;
mod pages;
mod pictures;
mod table;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    cell::RefCell,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Child, ClickEvent, ClipboardEntry, ClipboardItem, Cx, Element, ExternalPaths, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, LocalWindow, Menu, MenuBar, MenuItem,
    ParentElement as _, Pixels, Point, Styled as _, View, ViewRef, WindowHandle, WindowOptions, canvas,
    code::{self, Code},
    div,
    editor::{self, EditKey, Editor, EditorHost},
    file_panel::{self, FilePanel, Filter, PanelResult},
    instance::{self, Launch},
    metrics as m, px, style, theme,
    widgets::{
        Button, CheckBox, SCROLL_BAR, StringView, TextControl, TextField, TextFieldEvent, ToolBar, Unsaved, ask_to_save, button_row, heading, open_alert, open_app_alert,
        ruler::{self, Ruler, RulerEvent},
        text_field,
    },
};
use serde::{Deserialize, Serialize};

use doc::{Align, Change, Doc, Run, Style};

const APP_ID: &str = "olo.styled-edit";

/// The Font ▸ Color menu (Black is the document's text colour, so it
/// reads in dark mode too).
const COLORS: [(&str, Option<[u8; 3]>); 7] = [
    ("Black", None),
    ("Red", Some([220, 0, 0])),
    ("Green", Some([0, 150, 0])),
    ("Blue", Some([0, 0, 220])),
    ("Cyan", Some([0, 160, 180])),
    ("Magenta", Some([190, 0, 190])),
    ("Yellow", Some([210, 170, 0])),
];

// The menus' items with numbers in them, written out: a window says its
// menus at every body, and these were made again each time
// (`menus_say_the_commands_they_always_did` checks them).
/// `doc::Kind::ALL`'s commands, in its order.
const KIND_COMMANDS: [&str; 7] = ["kind:body", "kind:title", "kind:heading-1", "kind:heading-2", "kind:heading-3", "kind:quote", "kind:code"];
/// `doc::SIZES`' items, in its order.
const SIZE_ITEMS: [(&str, &str); 10] =
    [("9", "size:9"), ("10", "size:10"), ("11", "size:11"), ("12", "size:12"), ("14", "size:14"), ("18", "size:18"), ("24", "size:24"), ("36", "size:36"), ("48", "size:48"), ("72", "size:72")];
/// `COLORS`' commands, in its order.
const COLOR_COMMANDS: [&str; 7] = ["color:0", "color:1", "color:2", "color:3", "color:4", "color:5", "color:6"];
/// Markdown's Paragraph ▸ Heading 1 to 6.
const MD_HEADINGS: [(&str, &str); 6] =
    [("Heading 1", "md:heading-1"), ("Heading 2", "md:heading-2"), ("Heading 3", "md:heading-3"), ("Heading 4", "md:heading-4"), ("Heading 5", "md:heading-5"), ("Heading 6", "md:heading-6")];

/// Families per submenu of the Font menu.
const FAMILY_GROUP: usize = 24;

/// A document read in: its text, runs, paragraphs, header and footer,
/// and Wrap Lines.
type Imported = (String, Vec<Run>, Vec<doc::Para>, Option<doc::Page>, bool);

/// What a window (or a worker of the app's) asks of the app, through the
/// proxy, on its looper.
enum ToHub {
    Fonts(fonts::Event),
    /// A file to show in a window of its own (or its window forward).
    Open(PathBuf),
    /// A new, untitled Markdown document.
    New,
    /// A new, untitled Rich Text document (File ▸ New Rich Text).
    NewRich,
    /// A formatted document to read in as a new one, and what was read.
    /// The answer carries the window StyledEdit has expected since it
    /// started the read (`Hub::import`).
    Import(PathBuf),
    Imported(PathBuf, Box<Result<Imported, String>>, olo_kit::ExpectedWindow),
    /// A window's document is this file now (saved under another name).
    Showing(u64, Option<PathBuf>),
    /// A window couldn't read its file: it goes, and this is said.
    Failed(u64, String),
    Closed(u64),
    /// Open documents' files changed on disk (another program wrote one).
    OnDisk(Vec<PathBuf>),
    /// Something every window shows changed (spelling on or off, a word
    /// learnt): each says what it shows again (`true`: checks its
    /// spelling again).
    Again(bool),
    /// Quit: every window asked to close.
    Quit,
    /// Something a test does on the app's looper, with the hub.
    #[cfg(test)]
    Test(Box<dyn FnOnce(&mut Hub) + Send>),
}

/// What a document's window is told: by its workers, its panels and the
/// app.
enum DocMsg {
    /// The file `.0` as read, with its stamp from before the read (`.1`).
    Loaded(PathBuf, Stamp, std::io::Result<Box<doc::Loaded>>),
    /// Saved the document as it was at generation `.0` to `.1`.
    Saved(u64, PathBuf, std::io::Result<doc::Written>),
    OnDisk(Vec<PathBuf>),
    /// Whether the styles `.0` stores can be read (true: they can't; an
    /// error: the file is there and couldn't be looked at), for a window
    /// restored over it with unsaved changes.
    Styles(PathBuf, Stamp, std::io::Result<bool>),
    /// A picture to put in at the selection: its file, its size in
    /// pixels (none: it can't be read), the text pasted with it, which
    /// goes in instead when it can't, and the picture decoded, when its
    /// worker decoded it (a paste's), so it isn't decoded again.
    Picture(PathBuf, Option<(u32, u32)>, Option<String>, Option<Arc<olo_kit::RenderImage>>),
    /// One of its pictures decoded: drawn from now on.
    PictureLoaded(pictures::Loaded),
    /// A copy written in another format.
    Exported(PathBuf, Result<(), String>),
    /// The document sent to a printer (its title).
    Printed(String, Result<(), String>),
    /// The panel with this id answered. Its answer waits in the panel's
    /// box (`AnswerBox`).
    Answered(u64),
    /// Asked to close (Quit), as its close box asks.
    Leave,
    /// Closed, nothing asked (its file couldn't be read).
    Close,
    /// Something every window shows changed (`ToHub::Again`).
    Again(bool),
}

/// What to do once the document is saved (or its changes discarded).
#[derive(Clone, Copy, Debug, PartialEq)]
enum After {
    Nothing,
    Close,
    Revert,
}

/// What a window is doing with its file. It reads or writes one file at
/// a time, so no answer can arrive for a document the window no longer
/// holds, and no older writer can finish after a newer one. Requests
/// made while the window is busy are handled immediately (`DocView::save`,
/// `load`, `leave`); none are queued to run later.
#[derive(Clone, Debug, PartialEq)]
enum Work {
    Idle,
    /// Reading the file at this path (`load`; `loaded` takes its answer).
    Reading(PathBuf),
    /// Writing the document as it was at `generation` to `to`, and what
    /// follows once it is written (`save`; `saved` takes its answer).
    Writing {
        to: PathBuf,
        generation: u64,
        after: After,
    },
    /// Its file couldn't be opened, and the app is about to close the
    /// window (`cant_open`). Nothing is read or written any more.
    Closing,
}

/// Words in the selection (if any) and in the whole document.
type Words = (Option<usize>, usize);

/// How a document is shown and edited (Ben, 2026-11-05: "when opening a
/// markdown file StyledEdit should natively support the Markdown … and
/// in source mode it should be like a code editor").
// (One to a document: nothing is saved by boxing its parts.)
#[allow(clippy::large_enum_variant)]
enum Mode {
    /// A styled document: its styles its own, kept beside the file.
    Styled,
    /// Source code: the file's own text in the monospaced face, coloured
    /// by its language, with line numbers; `indent` is what Tab types.
    Code { code: Code, indent: String },
    /// Markdown: the file's own text as it looks, or as its source.
    Markdown(markdown::Look),
}

impl Mode {
    /// How a file opens: Markdown by its name, code by its name or `#!`
    /// line, otherwise (and whenever it has styles of its own) styled.
    fn for_file(path: &Path, text: &str, styled: bool) -> Mode {
        if styled {
            return Mode::Styled;
        }
        if markdown::is_markdown(path) {
            return Mode::Markdown(markdown::Look::new(false));
        }
        match code::detect(path, text.lines().next().unwrap_or("")) {
            Some(lang) => Mode::code(lang, text),
            None => Mode::Styled,
        }
    }

    fn code(lang: &'static code::Language, text: &str) -> Mode {
        Mode::Code { code: Code::new(lang, markdown::CODE), indent: indent_unit(text) }
    }

    fn is_styled(&self) -> bool {
        matches!(self, Mode::Styled)
    }

    /// Shown as code: source code, or Markdown as its source.
    fn is_source(&self) -> bool {
        match self {
            Mode::Styled => false,
            Mode::Code { .. } => true,
            Mode::Markdown(l) => l.source,
        }
    }

    /// What it's saved as across a reload ([`Mode::named`]).
    fn id(&self) -> String {
        match self {
            Mode::Styled => "styled".into(),
            Mode::Markdown(l) => if l.source { "markdown-source" } else { "markdown" }.into(),
            Mode::Code { code, .. } => code.language().id.into(),
        }
    }

    /// The mode saved as `id`, for `text`.
    fn named(id: &str, text: &str) -> Option<Mode> {
        Some(match id {
            "styled" => Mode::Styled,
            "markdown" => Mode::Markdown(markdown::Look::new(false)),
            "markdown-source" => Mode::Markdown(markdown::Look::new(true)),
            id => Mode::code(code::by_name(id)?, text),
        })
    }

    /// What the status line says it is.
    fn name(&self) -> Option<&'static str> {
        match self {
            Mode::Styled => None,
            Mode::Code { code, .. } => Some(code.language().name),
            Mode::Markdown(l) => Some(if l.source { "Markdown Source" } else { "Markdown" }),
        }
    }
}

/// What Tab types in source code: a tab if its lines are indented with
/// them, else as many spaces as its indents step by (two or four).
fn indent_unit(text: &str) -> String {
    let (mut tabs, mut spaces, mut twos) = (0, 0, 0);
    for line in text.lines().take(2000) {
        if line.starts_with('\t') {
            tabs += 1;
        } else if line.starts_with(' ') {
            spaces += 1;
            let n = line.len() - line.trim_start_matches(' ').len();
            if n % 4 == 2 {
                twos += 1;
            }
        }
    }
    if tabs > spaces {
        "\t".into()
    } else if spaces > 0 && twos * 5 > spaces {
        "  ".into()
    } else {
        "    ".into()
    }
}

/// A picture's file from what a Markdown document names (`![](file)`):
/// from its folder when relative, `%20` and the like decoded. None: on
/// the web (not fetched).
fn markdown_picture(src: &str, folder: Option<&Path>) -> Option<PathBuf> {
    if src.contains("://") && !src.starts_with("file://") {
        return None;
    }
    let src = src.strip_prefix("file://").unwrap_or(src);
    let mut bytes = Vec::with_capacity(src.len());
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = src.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            bytes.push(v);
            i += 3;
            continue;
        }
        bytes.push(b[i]);
        i += 1;
    }
    let p = PathBuf::from(String::from_utf8(bytes).ok()?);
    Some(match folder {
        Some(f) if p.is_relative() => f.join(p),
        _ => p,
    })
}

/// A document's window.
struct DocView {
    id: u64,
    shared: Arc<Shared>,
    /// A save is under way (an upgrade waits: `Shared::saving`).
    saving_said: Arc<AtomicBool>,
    /// None until first saved.
    path: Option<PathBuf>,
    /// "Untitled N" for a new document.
    untitled: usize,
    /// A Rich Text document: made by File ▸ New Rich Text, read in from
    /// a Word, OpenDocument or Rich Text file, or saved as Rich Text. Its
    /// Save proposes a .rtf, and Document ▸ Language calls it Rich Text
    /// even while it holds only words.
    rich: bool,
    /// The file an untitled copy was read in from (File ▸ Import, or a
    /// Word, OpenDocument or Rich Text file opened). Its Save panel starts
    /// in that file's folder with its name. Never `path`: Save never
    /// writes over the file a copy came from without asking.
    copied_from: Option<PathBuf>,
    /// The folder of the file this window read, its links followed: its
    /// pictures' paths are taken from there (a link to a document in
    /// another folder). None: `path`'s own folder.
    real_folder: Option<PathBuf>,
    /// The alert that a Save couldn't keep the header and footer was
    /// shown: once in a window.
    page_not_kept_said: bool,
    /// The header and footer are in this window only: the last save
    /// couldn't keep them beside the file. A window restored after an
    /// upgrade takes them back when its file has none of its own.
    page_only_here: bool,
    /// The header and footer a restored window takes back when its file,
    /// read again, has none (`page_only_here`).
    page_to_restore: Option<doc::Page>,
    doc: Doc,
    /// Shows and edits `doc` (a paragraph at a time: documents of any
    /// length stay quick).
    editor: Editor,
    ruler_view: Child<Ruler>,
    /// What the window is doing with its file: one thing at a time.
    work: Work,
    /// The next worker waits here for the tests before it touches the
    /// file (`tests::hold_next`).
    #[cfg(test)]
    held: Option<std::sync::mpsc::Receiver<()>>,
    /// Asking about unsaved changes (one alert at a time).
    asking: bool,
    latin1: bool,
    read_only: bool,
    /// The file's stored styles couldn't be read: it shows as plain text
    /// and read-only, so no Save here writes over what is left of them.
    /// Save As is the one way to write the file again.
    styles_unreadable: bool,
    /// A window restored with unsaved changes is looking at its file's
    /// styles (`DocMsg::Styles`). Such a window isn't read from its
    /// file, so nothing else would tell it the file is one it must not
    /// write: until it knows, its Save asks where, as for a read-only
    /// file.
    checking_styles: bool,
    /// The selection and view to come back to once loaded (after a
    /// reload).
    restore: Option<(Range<usize>, (usize, f32))>,
    /// The file as it was when what the window shows was read, or as
    /// our own save left it: another stamp is another program's change.
    on_disk: Stamp,
    /// Tests waiting for this window's workers (`tell_rest`).
    #[cfg(test)]
    at_rest: Vec<std::sync::mpsc::Sender<()>>,
    /// The misspelled word right-clicked. Forgotten when the text
    /// changes: its place is no longer the word's.
    spell: Option<Misspelled>,
    /// Words counted for the status line, and for which text and
    /// selection.
    words: Option<((u64, Range<usize>), Words)>,
    /// The ruler shows (Document ▸ Show Ruler).
    ruler: bool,
    /// The text is set on pages (Document ▸ Page View).
    page_view: bool,
    /// The tool bars show (Document ▸ Show Toolbars).
    tool_bars: bool,
    pictures: RefCell<pictures::Pictures>,
    /// The paper and pages the next PDF is made with (the Print panel's,
    /// when it chose a PDF).
    pdf_setup: Option<(olo_print::Paper, Option<(u32, u32)>)>,
    /// The file panels and the Print panel it has open. They close with
    /// the window (`window_closing`).
    panels: Vec<Panel>,
    /// The id of the panel opened last.
    last_panel: u64,
    /// Its Find and Replace windows, and its Header & Footer one.
    finds: [Option<LocalWindow<FindView>>; 2],
    margins: Option<LocalWindow<MarginsView>>,
    /// A picture pasted (its bytes, and the text that came with it), to
    /// put in once kept.
    pasted: Option<(Vec<u8>, Option<String>)>,
    /// Styled, source code or Markdown.
    mode: Mode,
    /// The link right-clicked in a Markdown document (Open Link).
    link: Option<String>,
    /// Source shows line numbers (Document ▸ Line Numbers).
    line_numbers: bool,
    /// Where a marker held on the ruler goes (a line down the text).
    guide: Option<f32>,
}

/// The document as the editor sees it: its text, styles in the fonts
/// they use, and edits that keep both (and undo) in step.
struct Styled<'a> {
    doc: &'a mut Doc,
    /// Its pictures, and the folder their relative paths are from (the
    /// document's).
    pictures: &'a RefCell<pictures::Pictures>,
    folder: Option<&'a Path>,
    pasted: &'a mut Option<(Vec<u8>, Option<String>)>,
    editable: bool,
    mode: &'a mut Mode,
    palette: &'a olo_theme::Palette,
    /// The text's width, for a Markdown picture's.
    width: f32,
}

impl Styled<'_> {
    /// Source code's syntax (a Markdown document's lines) told of the
    /// text's changes.
    fn sync(&mut self) {
        sync_mode(self.mode, self.doc);
    }

    /// The file Markdown picture `src` is in: one beside the document, or
    /// one on the web, fetched there.
    fn picture_path(pictures: &RefCell<pictures::Pictures>, folder: Option<&Path>, src: &str) -> Option<PathBuf> {
        if src.starts_with("https://") || src.starts_with("http://") {
            return Some(pictures.borrow_mut().web(src));
        }
        markdown_picture(src, folder)
    }

    /// A Markdown picture's size, if it's loaded (fit to the text).
    fn picture_size(pictures: &RefCell<pictures::Pictures>, folder: Option<&Path>, width: f32, src: &str) -> Option<(f32, f32)> {
        let path = Styled::picture_path(pictures, folder, src)?;
        let img = pictures.borrow_mut().image(&path)?;
        let s = img.size(0);
        Some(pictures::fit((s.width.0.max(1) as u32, s.height.0.max(1) as u32), width.max(40.0), 600.0))
    }
}

impl editor::Document for Styled<'_> {
    fn text(&self) -> &str {
        self.doc.text()
    }

    fn spans(&mut self, range: Range<usize>, out: &mut Vec<editor::Span>) {
        self.sync();
        let (pictures, folder, width) = (self.pictures, self.folder, self.width);
        match &mut *self.mode {
            Mode::Styled => self.doc.spans(range, &mut fonts::font, out),
            Mode::Code { code, .. } => code.spans(self.doc.text(), range, self.palette, out),
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                look.spans(self.doc.text(), range, self.palette, &mut |src| Styled::picture_size(pictures, folder, width, src), out);
            }
        }
    }

    fn link_at(&mut self, at: usize) -> Option<String> {
        match &mut *self.mode {
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                look.link_at(at)
            }
            _ => None,
        }
    }

    fn paragraph(&mut self, range: Range<usize>) -> editor::Paragraph {
        self.sync();
        let (pictures, folder, width) = (self.pictures, self.folder, self.width);
        match &mut *self.mode {
            Mode::Styled => {}
            Mode::Code { .. } => return editor::Paragraph::default(),
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                return look.paragraph(range, self.palette, &mut |src| {
                    let size = Styled::picture_size(pictures, folder, width, src)?;
                    let path = Styled::picture_path(pictures, folder, src)?;
                    let image = pictures.borrow_mut().image(&path);
                    Some(editor::Picture { image, size })
                });
            }
        }
        let mut f = self.doc.format(self.doc.para_index(range.start), self.doc.align);
        for (at, pic) in self.doc.pictures_in(range) {
            let image = self.pictures.borrow_mut().image(&pic.resolve(self.folder));
            f.pictures.push((at, editor::Picture { image, size: (pic.width, pic.height) }));
        }
        f
    }

    fn replace(&mut self, range: Range<usize>, text: &str, selection: Range<usize>) {
        self.doc.edit(range, text, selection);
        // (A paste's name taken: none left for what's typed next.)
        self.doc.name_next(None);
        self.sync();
    }

    fn copied(&mut self, range: Range<usize>) {
        self.doc.copied(range);
    }

    fn set_columns(&mut self, range: Range<usize>, columns: Vec<f32>) {
        table::set_columns(self.doc, self.doc.para_index(range.start), columns, range.start..range.start);
    }

    fn move_text(&mut self, from: Range<usize>, to: usize, selection: Range<usize>) -> Range<usize> {
        let r = self.doc.move_text(from, to, selection);
        self.sync();
        r
    }

    /// Markdown's Return goes on with the list or quotation it's in;
    /// source code's keeps the line's indent, and its Tab types the
    /// file's own indent (⇧Tab takes one away).
    fn types(&mut self, key: EditKey, sel: Range<usize>) -> Option<(Range<usize>, String, usize)> {
        if !self.editable {
            return None;
        }
        let text = self.doc.text();
        match (&mut *self.mode, key) {
            (Mode::Markdown(look), EditKey::Enter) => {
                look.sync(text, self.doc.generation);
                look.newline(text, sel)
            }
            (Mode::Code { .. }, EditKey::Enter) => {
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let indent: String = text[start..sel.start].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                let typed = format!("\n{indent}");
                let n = typed.len();
                (!indent.is_empty()).then_some((sel, typed, n))
            }
            // Lines selected: each indented, or outdented, by one.
            (Mode::Code { indent, .. }, EditKey::Tab | EditKey::BackTab) if !sel.is_empty() => {
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let end = sel.end - usize::from(sel.end > sel.start && text[..sel.end].ends_with('\n'));
                let end = text[end..].find('\n').map_or(text.len(), |i| end + i);
                let unit = indent.clone();
                let lines: Vec<String> = text[start..end]
                    .split('\n')
                    .map(|l| {
                        if key == EditKey::Tab {
                            if l.is_empty() { String::new() } else { format!("{unit}{l}") }
                        } else {
                            let take = if l.starts_with('\t') { 1 } else { (l.len() - l.trim_start_matches(' ').len()).min(unit.len().max(1)) };
                            l[take..].to_owned()
                        }
                    })
                    .collect();
                let made = lines.join("\n");
                let n = made.len();
                Some((start..end, made, n))
            }
            (Mode::Code { indent, .. }, EditKey::Tab) if sel.is_empty() && indent.as_str() != "\t" => {
                // To the next indent stop.
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let col = text[start..sel.start].chars().count();
                let n = indent.len() - col % indent.len();
                Some((sel, " ".repeat(n), n))
            }
            (Mode::Code { indent, .. }, EditKey::BackTab) if sel.is_empty() => {
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let line = &text[start..sel.start];
                let take = if line.starts_with('\t') { 1 } else { line.len() - line.trim_start_matches(' ').len().min(line.len()) };
                let take = take.min(if indent.as_str() == "\t" { 1 } else { indent.len() });
                (take > 0).then(|| {
                    let rest = line[take..].to_owned();
                    let n = rest.len();
                    (start..sel.start, rest, n)
                })
            }
            _ => None,
        }
    }

    fn takes_pictures(&self) -> bool {
        self.editable && self.mode.is_styled()
    }

    fn paste(&mut self, item: &ClipboardItem, _: Range<usize>) -> Option<String> {
        // Source code and Markdown take text alone.
        if !self.mode.is_styled() {
            return item.text();
        }
        // A picture on the clipboard goes in as one, when it's one
        // StyledEdit reads (not an empty one, nor a drawing in SVG); else
        // its text.
        for e in item.entries() {
            let bytes: &[u8] = match e {
                ClipboardEntry::Image(img) => &img.bytes,
                ClipboardEntry::Data(d) if d.mime.starts_with("image/") => &d.bytes,
                _ => continue,
            };
            if pictures::kind(bytes).is_some() {
                *self.pasted = Some((bytes.to_vec(), item.text()));
                return None;
            }
        }
        item.text()
    }

    /// Keys a list item takes before the editor: Return in an empty one
    /// ends the list (or steps out a level), Tab and ⇧Tab indent it more
    /// or less, Backspace at its start takes its marker away.
    fn key(&mut self, key: EditKey, sel: Range<usize>) -> bool {
        if !self.editable || !self.mode.is_styled() {
            return false;
        }
        let i = self.doc.para_index(sel.start);
        let para = self.doc.paras()[i].clone();
        if para.list == doc::List::None {
            return false;
        }
        let range = self.doc.para_range(i);
        let empty = sel.is_empty() && range.is_empty();
        let at_start = sel.is_empty() && sel.start == range.start;
        match key {
            EditKey::Enter if empty => {
                let out = para.level == 0;
                self.doc.set_paras(sel.clone(), sel, |p| if out { p.list = doc::List::None } else { p.level -= 1 });
            }
            EditKey::Tab => self.doc.set_paras(sel.clone(), sel, |p| p.level = (p.level + 1).min(doc::MAX_LEVEL)),
            EditKey::BackTab => self.doc.set_paras(sel.clone(), sel, |p| p.level = p.level.saturating_sub(1)),
            EditKey::Backspace if at_start && !empty => self.doc.set_paras(sel.clone(), sel, |p| p.list = doc::List::None),
            _ => return false,
        }
        true
    }
}

impl EditorHost for DocView {
    fn editor(&mut self, _: usize, cx: &mut Cx<Self>, f: &mut dyn FnMut(&mut Editor, &mut dyn editor::Document, &mut Cx<Self>)) {
        let editable = self.editable();
        let folder = self.real_folder.as_deref().or_else(|| self.path.as_deref().and_then(Path::parent));
        let palette = theme::palette();
        let width = self.editor.text_span().map_or(400.0, |s| s.1);
        let mut styled = Styled { doc: &mut self.doc, pictures: &self.pictures, folder, pasted: &mut self.pasted, editable, mode: &mut self.mode, palette: &palette, width };
        f(&mut self.editor, &mut styled, cx);
        styled.sync();
    }

    fn editor_shown(&self, _: usize) -> Option<(&Editor, &str)> {
        Some((&self.editor, self.doc.text()))
    }

    fn text_moved(&mut self, _: usize, (origin, width): (f32, f32), cx: &mut Cx<Self>) {
        self.ruler_view.update(cx, |r, cx| {
            r.follow(origin, width);
            cx.invalidate();
        });
    }

    fn edited(&mut self, _: usize, cx: &mut Cx<Self>) {
        // (Typed over: the misspelled word's place is no longer its.)
        self.spell = None;
        // A picture pasted: kept as a file (on a worker), then put in.
        if let Some((data, text)) = self.pasted.take() {
            let to = cx.messenger();
            let pasted = self.pictures.borrow().pasted();
            std::thread::spawn(move || {
                if let Ok(path) = pictures::hold(&data) {
                    // (Decoded whole before it goes in, once for each
                    // picture: a picture whose header reads but whose
                    // pixels don't is its text.)
                    let decoded = pasted.decoded(&path);
                    let px = decoded.as_ref().map(|d| d.1);
                    to.send(DocMsg::Picture(path, px, text, decoded.map(|d| d.0)));
                }
            });
        }
        cx.invalidate();
    }

    fn open_link(&mut self, _: usize, link: String, _: &mut Cx<Self>) {
        self.open(link);
    }

    fn context_menu(&mut self, _: usize, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let editable = self.editable();
        let spelling = self.shared.common().spelling;
        // On a misspelled word (the editor has put the caret in it): what
        // it might be, first.
        self.spell = None;
        if spelling
            && editable
            && let Some(checker) = olo_kit::spell::checker(&cx.invalidator())
            && let Some(r) = olo_kit::spell::word_at(self.doc.text(), self.editor.caret())
            && !checker.check(&self.doc.text()[r.clone()])
        {
            let word = self.doc.text()[r.clone()].to_owned();
            let guesses = checker.suggest(&word);
            self.spell = Some(Misspelled { at: r, word, guesses });
        }
        let selected = !self.bytes().is_empty();
        let mut menu = Menu::new("Edit");
        // On a link in a Markdown document: where it goes, first.
        self.link = match &mut self.mode {
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                look.link_at(self.editor.caret())
            }
            _ => None,
        };
        if self.link.is_some() {
            menu = menu.item("Open Link", "open-link").separator();
        }
        if let Some(Misspelled { guesses, .. }) = &self.spell {
            for (k, g) in guesses.iter().enumerate() {
                menu = menu.item(g.clone(), format!("spell:{k}"));
            }
            if guesses.is_empty() {
                menu = menu.item("No Guesses Found", "spell:none").enabled(false);
            }
            menu = menu.separator().item("Ignore Spelling", "spell:ignore").item("Learn Spelling", "spell:learn").separator();
        }
        // The Edit menu's own commands, so styles go along.
        let menu = menu
            .item("Cut", "cut")
            .enabled(selected)
            .keys("⌘X")
            .item("Copy", "copy")
            .enabled(selected)
            .keys("⌘C")
            .item("Paste", "paste")
            .keys("⌘V")
            .separator()
            .item("Select All", "select-all")
            .keys("⌘A");
        let menu = as_runs(menu, self);
        let me = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, at, move |cmd, cx| {
            let cmd = cmd.to_owned();
            me.update(cx, move |d, cx| d.run(&cmd, cx));
        });
    }
}

impl DocView {
    /// Opens link `to` (Open Link, or the command key and a click): a
    /// file from the document's folder, a URL by what opens it, on a
    /// worker (it may start an app). Not a link within the document
    /// (`#heading`).
    fn open(&self, to: String) {
        if to.starts_with('#') {
            return;
        }
        let target = match olo_xdg::open::Target::parse(&to) {
            olo_xdg::open::Target::Path(p) if p.is_relative() => olo_xdg::open::Target::Path(self.folder().map_or(p.clone(), |f| f.join(p))),
            t => t,
        };
        std::thread::spawn(move || {
            if let Err(e) = olo_xdg::open::open(&target) {
                tracing::warn!("opening {to}: {e}");
            }
        });
    }

    fn new(id: u64, shared: Arc<Shared>, path: Option<PathBuf>, untitled: usize, cx: &mut Cx<Self>) -> DocView {
        let ruler_view = cx.new_view(|_| Ruler::new());
        cx.subscribe(&ruler_view, |d: &mut DocView, e: &RulerEvent, cx| d.ruled(e, cx));
        let saving_said = Arc::new(AtomicBool::new(false));
        {
            let mut saving = shared.saving.lock().unwrap_or_else(|e| e.into_inner());
            saving.retain(|s| s.strong_count() > 0);
            saving.push(Arc::downgrade(&saving_said));
        }
        // Its pictures, decoded on workers, come to it.
        let mut pictures = pictures::Pictures::default();
        let to = cx.messenger();
        pictures.set_sender(move |loaded| {
            to.send(DocMsg::PictureLoaded(loaded));
        });
        let (ruler, tool_bars) = (shared.ruler.load(Ordering::Relaxed), shared.tool_bars.load(Ordering::Relaxed));
        DocView {
            id,
            shared,
            saving_said,
            path,
            untitled,
            doc: Doc::new(String::new(), None),
            editor: Editor::new(),
            ruler_view,
            work: Work::Idle,
            #[cfg(test)]
            held: None,
            asking: false,
            latin1: false,
            read_only: false,
            rich: false,
            copied_from: None,
            real_folder: None,
            page_not_kept_said: false,
            page_only_here: false,
            page_to_restore: None,
            styles_unreadable: false,
            checking_styles: false,
            restore: None,
            on_disk: Stamp::Missing,
            #[cfg(test)]
            at_rest: Vec::new(),
            spell: None,
            words: None,
            ruler,
            page_view: false,
            tool_bars,
            pictures: RefCell::new(pictures),
            pdf_setup: None,
            panels: Vec::new(),
            last_panel: 0,
            finds: [None, None],
            margins: None,
            pasted: None,
            mode: Mode::Styled,
            link: None,
            line_numbers: true,
            guide: None,
        }
    }

    /// The ruler changed the caret's paragraph's indents and tabs: the
    /// selected paragraphs take them (one step to undo).
    fn ruled(&mut self, e: &RulerEvent, cx: &mut Cx<Self>) {
        if let RulerEvent::Changed(s) = e
            && !self.read_only
            && !self.loading()
        {
            let bytes = self.bytes();
            let r = self.doc.paras_in(bytes.clone());
            let whole = self.doc.para_range(r.start).start..self.doc.para_range(r.end - 1).end;
            self.doc.set_paras(bytes.clone(), bytes, |p| {
                if p.row.is_none() {
                    p.set_ruler(s);
                }
            });
            self.editor.restyled(whole);
        }
        cx.invalidate();
    }

    /// The words in the selection (if any) and in all of it, counted again
    /// when either changes; None for a document too long to count on the
    /// way (a millisecond's worth).
    fn word_count(&mut self) -> Option<Words> {
        const MOST: usize = 1 << 20;
        if self.doc.text().len() > MOST {
            return None;
        }
        let sel = self.bytes();
        let key = (self.doc.generation, sel.clone());
        if let Some((k, w)) = &self.words
            && *k == key
        {
            return Some(*w);
        }
        // (A picture isn't a word.)
        let count = |t: &str| t.split(|c: char| c.is_whitespace() || c == editor::PICTURE).filter(|w| !w.is_empty()).count();
        let text = self.doc.text();
        let w = ((!sel.is_empty()).then(|| count(&text[sel.clone()])), count(text));
        self.words = Some((key, w));
        Some(w)
    }

    fn title(&self) -> String {
        match &self.path {
            Some(p) => file_name(p),
            None => format!("Untitled {}", self.untitled),
        }
    }

    /// The window's title, as the document is now called.
    fn set_title(&self, cx: &mut Cx<Self>) {
        cx.set_window_title(self.title());
    }

    /// The selection (bytes of the text).
    fn bytes(&self) -> Range<usize> {
        self.editor.selection()
    }

    fn selected_text(&self) -> &str {
        &self.doc.text()[self.bytes()]
    }

    /// The document changed under the editor (undo, Replace): show it,
    /// selecting `select`.
    fn changed(&mut self, change: Change, select: Range<usize>) {
        self.spell = None;
        self.sync_code();
        self.editor.replaced(self.doc.text(), change.removed, change.inserted);
        self.editor.select(self.doc.text(), select);
    }

    /// Source code's syntax told of the text's changes (undo, Replace).
    fn sync_code(&mut self) {
        sync_mode(&mut self.mode, &mut self.doc);
    }

    /// Shown as `mode` from now (the text the same, its place kept).
    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.doc.keep_edits(!self.mode.is_styled());
        if let Mode::Code { code, .. } = &mut self.mode {
            code.reset();
        }
        self.editor.relayout();
    }

    /// A new document (loaded, restored), selecting `select`.
    fn reset(&mut self, doc: Doc, select: Range<usize>) {
        self.doc = doc;
        self.doc.keep_edits(!self.mode.is_styled());
        if let Mode::Code { code, .. } = &mut self.mode {
            code.reset();
        }
        // (Its generations start again: the count kept was the old one's.)
        self.words = None;
        self.spell = None;
        self.editor.reset(self.doc.text());
        self.editor.select(self.doc.text(), select);
    }

    /// Document ▸ Language: shown as styled text, Markdown, or source code
    /// in language `id`.
    fn choose_language(&mut self, id: &str) {
        let mode = match id {
            "styled" => Mode::Styled,
            "markdown" => Mode::Markdown(markdown::Look::new(false)),
            id => match code::by_name(id) {
                Some(lang) => Mode::code(lang, self.doc.text()),
                None => return,
            },
        };
        // (Styles would be lost: a styled document with its own stays,
        // and so does a Rich Text file, as the menu has it.)
        if !matches!(mode, Mode::Styled) && (self.is_rich_text_file() || self.mode.is_styled() && !self.doc.is_plain()) {
            return;
        }
        self.set_mode(mode);
    }

    /// Whether the window's file has a Rich Text name, or the name it is
    /// being saved under now has: it is saved as Rich Text, so it is
    /// shown as that and no other language. (Switched while the first
    /// save is written, the next would write its source over the file.)
    fn is_rich_text_file(&self) -> bool {
        let writing = match &self.work {
            Work::Writing { to, .. } => Some(to.as_path()),
            _ => None,
        };
        self.path.as_deref().into_iter().chain(writing).any(doc::is_rich_text)
    }

    /// A Markdown document's own commands: styles and paragraphs made with
    /// its marks. Whether `command` was one.
    fn markdown_command(&mut self, command: &str) -> bool {
        if !self.editable() {
            return false;
        }
        use markdown::Make;
        match command {
            "bold" => self.md_wrap("**"),
            "italic" => self.md_wrap("*"),
            "strikeout" => self.md_wrap("~~"),
            "md:code" => self.md_wrap("`"),
            "md:link" => {
                // [the selection](), the caret where the address goes.
                let sel = self.bytes();
                let typed = format!("[{}]()", &self.doc.text()[sel.clone()]);
                let at = sel.start + typed.len() - 1;
                let change = self.doc.replace(sel.clone(), &typed, sel);
                self.changed(change, at..at);
            }
            "md:body" => self.md_lines(Make::Body),
            "md:quote" => self.md_lines(Make::Quote),
            "list-bullet" => self.md_lines(Make::Bullets),
            "list-number" => self.md_lines(Make::Numbers),
            "md:tasks" => self.md_lines(Make::Tasks),
            c => match c.strip_prefix("md:heading-").and_then(|n| n.parse::<u8>().ok()) {
                Some(n) => self.md_lines(Make::Heading(n)),
                None => return false,
            },
        }
        true
    }

    /// The selection between `mark`s (`**` bold): taken away if it's
    /// already between them.
    fn md_wrap(&mut self, mark: &str) {
        let sel = self.bytes();
        let text = self.doc.text();
        let m = mark.len();
        let around = sel.start >= m && text.get(sel.start - m..sel.start) == Some(mark) && text.get(sel.end..sel.end + m) == Some(mark);
        if around {
            if let Some(change) = self.doc.replace_all(&[sel.start - m..sel.start, sel.end..sel.end + m], "", sel.clone()) {
                self.changed(change, sel.start - m..sel.end - m);
            }
        } else {
            let typed = format!("{mark}{}{mark}", &text[sel.clone()]);
            let change = self.doc.replace(sel.clone(), &typed, sel.clone());
            self.changed(change, sel.start + m..sel.end + m);
        }
    }

    /// The selection's lines made `make` (a heading, a list), as one step.
    fn md_lines(&mut self, make: markdown::Make) {
        let sel = self.bytes();
        let r = self.doc.paras_in(sel.clone());
        let whole = self.doc.para_range(r.start).start..self.doc.para_range(r.end - 1).end;
        let was = &self.doc.text()[whole.clone()];
        let made = markdown::make_lines(was, make);
        if made == was {
            return;
        }
        let change = self.doc.replace(whole.clone(), &made, sel.clone());
        let to = if sel.is_empty() { whole.start + made.len()..whole.start + made.len() } else { whole.start..whole.start + made.len() };
        self.changed(change, to);
    }

    /// The folder its relative paths (Markdown's pictures and links) are
    /// taken from: its file's, its links followed.
    fn folder(&self) -> Option<&Path> {
        self.real_folder.as_deref().or_else(|| self.path.as_deref().and_then(Path::parent))
    }

    /// Where Save As starts and the name it proposes. A file: its own
    /// folder and name. Without one, a name ending as the window would
    /// write it now (.md, a language's own, .rtf, or .txt for words
    /// alone): a copy's in the folder of the file it came from, with its
    /// name, so a copy made Markdown or code is never proposed over the
    /// Rich Text it came from; untitled, the home folder and its title.
    fn proposed(&self) -> (PathBuf, String) {
        if let Some(path) = &self.path {
            return (path.parent().map_or_else(home, Path::to_path_buf), file_name(path));
        }
        let extension = match &self.mode {
            Mode::Markdown(_) => "md",
            Mode::Code { code, .. } => code.language().extensions.first().copied().unwrap_or("txt"),
            Mode::Styled if self.rich || !self.doc.is_plain() => "rtf",
            Mode::Styled => "txt",
        };
        if let Some(source) = &self.copied_from {
            let stem = source.file_stem().map_or_else(|| self.title(), |s| s.to_string_lossy().into_owned());
            return (source.parent().map_or_else(home, Path::to_path_buf), format!("{stem}.{extension}"));
        }
        (home(), format!("{}.{extension}", self.title()))
    }

    /// What it's printed and exported as, if not its own styles
    /// (Markdown as it looks, code coloured).
    fn source(&self) -> Option<convert::Source> {
        match &self.mode {
            Mode::Styled => None,
            Mode::Markdown(_) => Some(convert::Source::Markdown(self.folder().map(Path::to_path_buf))),
            Mode::Code { code, .. } => Some(convert::Source::Code(code.language())),
        }
    }

    /// Select bytes `r` of the text.
    fn select_bytes(&mut self, r: Range<usize>) {
        self.editor.select(self.doc.text(), r);
    }

    /// The status line: where the caret is and what the file is.
    fn status(&mut self) -> String {
        let (line, col) = self.editor.line_col(self.doc.text(), self.editor.caret());
        let mut info = format!("Line {line}, Column {col}");
        if let Some(words) = self.word_count() {
            let n = |k: usize| if k == 1 { "1 word".to_owned() } else { format!("{k} words") };
            info.push_str("   ");
            info.push_str(&match words {
                (Some(sel), all) => format!("{sel} of {}", n(all)),
                (None, all) => n(all),
            });
        }
        if self.loading() {
            info = "Loading…".into();
        }
        if self.saving() {
            info.push_str("   Saving…");
        }
        // (In the person's language, with what an alert said about it.)
        if self.read_only {
            info.push_str("   ");
            info.push_str(olo_kit::words::tr("Read-only"));
        }
        if self.styles_unreadable {
            info.push_str("   ");
            info.push_str(olo_kit::words::tr("Styles unreadable"));
        }
        if self.latin1 {
            info.push_str("   Latin-1 (saved as UTF-8)");
        }
        if let Some(name) = self.mode.name() {
            info.push_str("   ");
            info.push_str(name);
        }
        info
    }

    /// A command about the document itself (its styles, layout, undo).
    fn edit_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        match command {
            "source" => {
                if let Mode::Markdown(look) = &mut self.mode {
                    look.source = !look.source;
                    self.editor.relayout();
                }
                return cx.invalidate();
            }
            "line-numbers" => {
                self.line_numbers = !self.line_numbers;
                return cx.invalidate();
            }
            "open-link" => {
                // A link to a file is from the document's folder; opened by
                // what opens its kind, on a worker (it may start an app).
                // (Not a link within the document, `#heading`.)
                if let Some(to) = self.link.take() {
                    self.open(to);
                }
                return;
            }
            c if c.starts_with("language:") => {
                self.choose_language(&c["language:".len()..]);
                return cx.invalidate();
            }
            _ => {}
        }
        if matches!(self.mode, Mode::Markdown(_)) && self.markdown_command(command) {
            return cx.invalidate();
        }
        // (Styles are a styled document's alone.)
        let style_command = ["bold", "italic", "underline", "strikeout", "indent-more", "indent-less", "list-bullet", "list-number"].contains(&command)
            || ["align-", "kind:", "size:", "color:", "family:", "table:", "picture:"].iter().any(|p| command.starts_with(p));
        if !self.mode.is_styled() && style_command {
            return;
        }
        // The step it makes, named for it (Edit ▸ Undo Bold); a paste's
        // name is taken by the paste, which comes after.
        self.doc.name_next(step_name(command));
        self.doc_command(command, cx);
        if command != "paste" {
            self.doc.name_next(None);
        }
    }

    /// The document's part of `command`: undo, the clipboard, styles.
    fn doc_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        let selection = self.bytes();
        let bytes = selection.clone();
        let restyle = |d: &mut DocView, f: &dyn Fn(&mut Style)| {
            d.doc.restyle(bytes.clone(), selection.clone(), f);
            d.editor.restyled(bytes.clone());
        };
        match command {
            "undo" | "redo" => {
                let to = if command == "undo" { self.doc.undo(selection) } else { self.doc.redo(selection) };
                if let Some((to, change)) = to {
                    self.changed(change, to);
                }
            }
            "copy" | "cut" => {
                self.doc.copied(bytes.clone());
                olo_kit::clipboard::write(ClipboardItem::new_string(self.selected_text().to_owned()));
                if command == "cut" && self.editable() {
                    let change = self.doc.replace(bytes, "", selection.clone());
                    self.changed(change, selection.start..selection.start);
                }
            }
            "paste" => {
                editor::edit(self, 0, editor::Edit::Paste, cx);
            }
            "clear" => {
                let change = self.doc.replace(bytes, "", selection.clone());
                self.changed(change, selection.start..selection.start);
            }
            "select-all" => {
                let all = 0..self.doc.text().len();
                self.editor.select(self.doc.text(), all);
            }
            c if c.starts_with("picture:") => {
                let Some(pic) = picture_selected(&self.doc, bytes.clone()) else { return };
                let k = match c {
                    "picture:fit" => PICTURE_ROOM.0 / pic.width,
                    "picture:larger" => 1.25,
                    _ => 0.8,
                };
                restyle(self, &|s| {
                    if let Some(p) = &mut s.picture {
                        (p.width, p.height) = ((p.width * k).round().max(4.0), (p.height * k).round().max(4.0));
                    }
                });
            }
            "bold" => {
                let on = !self.doc.style_at(bytes.start).bold;
                restyle(self, &|s| s.bold = on);
            }
            "italic" => {
                let on = !self.doc.style_at(bytes.start).italic;
                restyle(self, &|s| s.italic = on);
            }
            "underline" => {
                let on = !self.doc.style_at(bytes.start).underline;
                restyle(self, &|s| s.underline = on);
            }
            "strikeout" => {
                let on = !self.doc.style_at(bytes.start).strikeout;
                restyle(self, &|s| s.strikeout = on);
            }
            "align-left" | "align-center" | "align-right" | "align-justify" => {
                let a = match command {
                    "align-center" => Align::Center,
                    "align-right" => Align::Right,
                    "align-justify" => Align::Justify,
                    _ => Align::Left,
                };
                let base = self.doc.align;
                self.doc.set_paras(bytes, selection, |p| p.align = (a != base).then_some(a));
            }
            "list-bullet" | "list-number" => {
                let list = if command == "list-bullet" { doc::List::Bullet } else { doc::List::Number };
                // On if the first paragraph isn't in this kind of list yet.
                let on = self.doc.paras()[self.doc.para_index(bytes.start)].list != list;
                self.doc.set_paras(bytes, selection, |p| p.list = if on { list } else { doc::List::None });
            }
            c if c.starts_with("spell:") => {
                // A guess for the misspelled word, in its place.
                let guess = c.strip_prefix("spell:").and_then(|k| k.parse::<usize>().ok());
                if let Some(k) = guess
                    && self.misspelled().is_some()
                    && let Some(Misspelled { at: r, guesses, .. }) = self.spell.take()
                    && let Some(g) = guesses.get(k)
                {
                    let change = self.doc.replace(r.clone(), g, selection);
                    self.changed(change, r.start + g.len()..r.start + g.len());
                }
            }
            c if c.starts_with("table:") => {
                let caret = self.editor.caret().min(self.doc.text().len());
                let i = self.doc.para_index(caret);
                let doc = &mut self.doc;
                let done = match c {
                    "table:insert" => table::insert(doc, i, 3, 3, selection),
                    "table:convert" => table::convert(doc, bytes, true, selection),
                    "table:text" => table::convert(doc, bytes, false, selection),
                    "table:header" => table::toggle_header(doc, i, selection),
                    "table:row-above" => table::add_row(doc, i, false, selection),
                    "table:row-below" => table::add_row(doc, i, true, selection),
                    "table:column-before" => table::add_column(doc, i, caret, false, selection),
                    "table:column-after" => table::add_column(doc, i, caret, true, selection),
                    "table:delete-row" => table::delete_rows(doc, i..i + 1, selection),
                    "table:delete-column" => table::delete_column(doc, i, caret, selection),
                    "table:delete" => table::table_of(doc, i).and_then(|t| table::delete_rows(doc, t, selection)),
                    "table:even" => table::even_columns(doc, i, selection),
                    _ => None,
                };
                if let Some((change, select)) = done {
                    self.changed(change, select);
                    // Rows set otherwise, beyond what the text change touched.
                    self.editor.relayout();
                }
            }
            "indent-more" => self.doc.set_paras(bytes, selection, |p| p.level = (p.level + 1).min(doc::MAX_LEVEL)),
            "indent-less" => self.doc.set_paras(bytes, selection, |p| p.level = p.level.saturating_sub(1)),
            "wrap" => {
                self.doc.wrap = !self.doc.wrap;
                // Layout changes are edits too (they're saved with the file).
                self.doc.generation += 1;
            }
            "ruler" => self.ruler = !self.ruler,
            "tool-bars" => self.tool_bars = !self.tool_bars,
            "page-view" => {
                self.page_view = !self.page_view;
                // (Set on pages, lines wrap.)
                self.doc.wrap |= self.page_view;
            }
            c if c.starts_with("kind:") => {
                let Some((kind, ..)) = doc::Kind::ALL.into_iter().find(|(_, _, id)| Some(*id) == c.strip_prefix("kind:")) else { return };
                let r = self.doc.paras_in(bytes.clone());
                let whole = self.doc.para_range(r.start).start..self.doc.para_range(r.end - 1).end;
                self.doc.set_kind(bytes, selection, kind);
                self.editor.restyled(whole);
            }
            c => {
                if let Some(size) = c.strip_prefix("size:").and_then(|s| s.parse::<f32>().ok()) {
                    restyle(self, &|s| s.size = size);
                } else if let Some(k) = c.strip_prefix("color:").and_then(|s| s.parse::<usize>().ok())
                    && let Some((_, rgb)) = COLORS.get(k)
                {
                    restyle(self, &|s| s.color = *rgb);
                } else if let Some(family) = c.strip_prefix("family:") {
                    restyle(self, &|s| s.family = family.to_owned());
                } else {
                    return;
                }
            }
        }
        cx.invalidate();
    }
}

/// What the step a command makes is called (Edit ▸ Undo *Bold*); None:
/// what the edit calls it.
fn step_name(command: &str) -> Option<&'static str> {
    Some(match command {
        "cut" => "Cut",
        "clear" => "Delete",
        "paste" => "Paste",
        "bold" => "Bold",
        "italic" => "Italic",
        "underline" => "Underline",
        "strikeout" => "Strikeout",
        "indent-more" | "indent-less" => "Indent",
        "list-bullet" | "list-number" => "List",
        c if c.starts_with("align-") => "Alignment",
        c if c.starts_with("kind:") => "Paragraph Style",
        c if c.starts_with("size:") => "Size",
        c if c.starts_with("color:") => "Color",
        c if c.starts_with("family:") => "Font",
        c if c.starts_with("table:") => "Table",
        c if c.starts_with("picture:") => "Picture Size",
        _ => return None,
    })
}

/// Font ▸ Size, checking the size where the selection starts.
fn size_menu(cur: &Style) -> Menu {
    let mut size = Menu::new("Size");
    for (s, (label, command)) in doc::SIZES.into_iter().zip(SIZE_ITEMS) {
        size = size.item(label, command).checked(cur.size == s);
    }
    size
}

/// Font ▸ Color, each with its swatch (Black the document's text colour,
/// `ink`, as it shows).
fn color_menu(cur: &Style, ink: olo_kit::Hsla) -> Menu {
    let mut color = Menu::new("Color");
    for (k, (name, rgb)) in COLORS.iter().enumerate() {
        color = color.item(*name, COLOR_COMMANDS[k]).checked(cur.color == *rgb).swatch(rgb.map_or(ink, rgb_color));
    }
    color
}

fn rgb_color([r, g, b]: [u8; 3]) -> olo_kit::Hsla {
    olo_kit::Rgba { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a: 1.0 }.into()
}

/// `menu` with the font families after it: the system font, those the
/// document uses, then all of them in alphabetical groups (menus don't
/// scroll), the one where the selection starts checked.
fn families(mut font: Menu, app: &Common, d: &DocView, cur: &Style) -> Menu {
    font = font.item("System Font", "family:").checked(cur.family.is_empty());
    let mut used: Vec<&str> = d.doc.runs().iter().map(|r| r.style.family.as_str()).filter(|f| !f.is_empty() && *f != doc::MONOSPACE).collect();
    used.sort_unstable();
    used.dedup();
    for f in &used {
        font = font.item(f.to_string(), format!("family:{f}")).checked(cur.family == *f);
    }
    if !app.fonts.groups.is_empty() {
        font = font.separator();
        for group in &app.fonts.groups {
            // (Made once, words shared: only the one where the selection
            // starts is checked here.)
            let mut group = group.clone();
            if !cur.family.is_empty() {
                for item in &mut group.items {
                    if let MenuItem::Action(a) = item {
                        a.checked = a.label == cur.family;
                    }
                }
            }
            font = font.submenu(group);
        }
    }
    font
}

/// The Font menu's groups of `families` (alphabetical, a group's title
/// its guide words), each family's item `family:` and its name.
fn family_groups(families: &[String]) -> Vec<Menu> {
    let chunks: Vec<&[String]> = families.chunks(FAMILY_GROUP).collect();
    chunks.iter().zip(guide_words(&chunks)).map(|(chunk, title)| chunk.iter().fold(Menu::new(title), |group, f| group.item(f.clone(), format!("family:{f}")))).collect()
}

/// The tool bars: along the top, the file's and editing's commands and
/// the text's style (wrapping to a second row in a narrow window); down
/// the side, what goes in and how the document shows. Every tool is one
/// of `menus`' commands.
fn tool_bars(cx: &Cx<DocView>, d: &DocView, menus: &[Menu], ink: olo_kit::Hsla) -> (ToolBar, ToolBar) {
    let editable = d.editable();
    let cur = d.doc.style_at(d.bytes().start);
    // (The pickers' menus are made as they open, from the document then.)
    fn style_now(d: &DocView) -> Style {
        d.doc.style_at(d.bytes().start)
    }
    let fonts = cx.asks(|d: &mut DocView, _: &(), _| families(Menu::new("Font"), &d.shared.common(), d, &style_now(d)));
    let sizes = cx.asks(|d: &mut DocView, _: &(), _| size_menu(&style_now(d)));
    let colors = cx.asks(move |d: &mut DocView, _: &(), _| color_menu(&style_now(d), ink));
    let family = if cur.family.is_empty() { olo_kit::words::tr("System Font").to_owned() } else { cur.family.clone() };
    let color = COLORS.iter().find(|(_, rgb)| *rgb == cur.color).map_or("Other", |(name, _)| name);
    let top = ToolBar::new("tools", "Tools", cx.listener(|d: &mut DocView, command: &str, cx| d.run(command, cx)))
        .command("new", "new-document")
        .command("open", "folder-open")
        .command("save", "save-document")
        .command("print", "printer")
        .separator()
        .command("undo", "undo")
        .command("redo", "redo")
        .separator()
        .command("cut", "cut")
        .command("copy", "copy")
        .command("paste", "paste")
        .separator()
        .command("find", "query")
        .toggle("spelling", "spelling")
        .separator()
        .toggle("bold", "format-bold")
        .toggle("italic", "format-italic")
        .toggle("underline", "format-underline")
        .toggle("strikeout", "format-strikeout")
        .separator()
        .picker("Font", family, 132.0, move |cx| fonts(&(), cx).unwrap_or_else(|| Menu::new("Font")))
        .enabled(editable)
        .picker("Size", format!("{}", cur.size), 52.0, move |cx| sizes(&(), cx).unwrap_or_else(|| Menu::new("Size")))
        .enabled(editable)
        .colors("Color", color, Some(cur.color.map_or(ink, rgb_color)), move |cx| colors(&(), cx).unwrap_or_else(|| Menu::new("Color")))
        .enabled(editable)
        .separator()
        .toggle("align-left", "align-left")
        .toggle("align-center", "align-center")
        .toggle("align-right", "align-right")
        .toggle("align-justify", "align-justify")
        .separator()
        .toggle("list-bullet", "list-bullets")
        .toggle("list-number", "list-numbers")
        .separator()
        .command("indent-less", "indent-less")
        .command("indent-more", "indent-more")
        .rows(2)
        .menus(menus);
    let side = ToolBar::new("insert", "Insert", cx.listener(|d: &mut DocView, command: &str, cx| d.run(command, cx)))
        .vertical()
        .command("insert-picture", "image")
        .command("table:insert", "insert-table")
        .command("margins", "header-footer")
        .separator()
        .toggle("page-view", "page-view")
        .toggle("ruler", "ruler")
        .toggle("wrap", "wrap-lines")
        .menus(menus);
    (top, side)
}

/// The menus a document's window has (`ink`: the document's text colour,
/// for Font ▸ Color's Black).
fn doc_menus(app: &Common, d: &DocView, ink: olo_kit::Hsla) -> Vec<Menu> {
    let has_sel = !d.bytes().is_empty();
    let editable = d.editable();
    // (Its settings: fonts, and which app opens which documents.)
    let file = Menu::new("File")
        .app_items(Some("styled-edit"))
        .item("New", "new")
        .key("n")
        .item("New Rich Text", "new-rich")
        .shift_key("n")
        .item("Open…", "open")
        .key("o")
        .separator()
        .item("Save", "save")
        .key("s")
        .enabled(d.doc.edited() || d.path.is_none())
        .item("Save As…", "save-as")
        .shift_key("s")
        .item("Revert to Saved…", "revert")
        .enabled(d.path.is_some() && d.doc.edited() && !d.saving())
        .separator()
        .item("Print…", "print")
        .key("p")
        .separator()
        .item("Import…", "import")
        .submenu(
            Menu::new("Export")
                .item("PDF…", "export:pdf")
                .item("Word Document…", "export:docx")
                .item("OpenDocument Text…", "export:odt")
                .item("Rich Text (RTF)…", "export:rtf")
                .separator()
                .item("Markdown…", "export:md")
                .item("Web Page (HTML)…", "export:html"),
        )
        .separator()
        .item(olo_kit::tracker::LABEL, olo_kit::tracker::COMMAND)
        .enabled(d.path.is_some())
        .close_quit();
    // The picture selected, alone.
    let picked = picture_selected(&d.doc, d.bytes());
    // (Each step named, as every app's: Undo Typing, Redo Bold.)
    let edit = olo_kit::undo::edit_items_named(Menu::new("Edit"), d.doc.undo_name().filter(|_| editable), d.doc.redo_name().filter(|_| editable))
        .separator()
        .item("Cut", "cut")
        .key("x")
        .enabled(has_sel)
        .item("Copy", "copy")
        .key("c")
        .enabled(has_sel)
        .item("Paste", "paste")
        .key("v")
        .item("Clear", "clear")
        .enabled(has_sel)
        .separator()
        .item("Insert Picture…", "insert-picture")
        .submenu(all_enabled(Menu::new("Picture Size").item("Fit Page Width", "picture:fit").item("Larger", "picture:larger").item("Smaller", "picture:smaller"), picked.is_some()))
        .separator()
        .item("Select All", "select-all")
        .key("a")
        .separator()
        .find_items(!app.search.find.is_empty())
        .find_selection(has_sel)
        .item("Replace…", "replace")
        .key("r")
        .item("Replace Same", "replace-same")
        .key("t")
        .enabled(!app.search.find.is_empty())
        .separator()
        .item("Check Spelling While Typing", "spelling")
        .checked(app.spelling);

    // The style where the selection starts (or what typing will use).
    let cur = d.doc.style_at(d.bytes().start);
    let font = Menu::new("Font")
        .submenu(size_menu(&cur))
        .submenu(color_menu(&cur, ink))
        .separator()
        .item("Bold", "bold")
        .key("b")
        .checked(cur.bold)
        .item("Italic", "italic")
        .key("i")
        .checked(cur.italic)
        .item("Underline", "underline")
        .key("u")
        .checked(cur.underline)
        .item("Strikeout", "strikeout")
        .checked(cur.strikeout)
        .separator();
    let font = families(font, app, d, &cur);
    // The paragraph the selection starts in.
    let para = d.doc.paras()[d.doc.para_index(d.bytes().start)].clone();
    let align = para.align.unwrap_or(d.doc.align);
    let mut kinds = Menu::new("Style");
    for ((k, label, _), command) in doc::Kind::ALL.into_iter().zip(KIND_COMMANDS) {
        kinds = kinds.item(label, command).checked(para.kind == k);
    }
    let paragraph = Menu::new("Paragraph")
        .submenu(kinds)
        .separator()
        .item("Bulleted List", "list-bullet")
        .checked(para.list == doc::List::Bullet)
        .item("Numbered List", "list-number")
        .checked(para.list == doc::List::Number)
        .separator()
        .item("Indent More", "indent-more")
        .enabled(para.level < doc::MAX_LEVEL)
        .item("Indent Less", "indent-less")
        .enabled(para.level > 0)
        .separator()
        .item("Align Left", "align-left")
        .checked(align == Align::Left)
        .item("Align Center", "align-center")
        .checked(align == Align::Center)
        .item("Align Right", "align-right")
        .checked(align == Align::Right)
        .item("Justify", "align-justify")
        .checked(align == Align::Justify);
    // The table the caret is in, if any.
    let here = d.doc.para_index(d.editor.caret().min(d.doc.text().len()));
    let in_table = table::table_of(&d.doc, here);
    let header = in_table.as_ref().is_some_and(|t| d.doc.paras()[t.start].row.as_ref().is_some_and(|r| r.header));
    let one_column = in_table.as_ref().is_none_or(|t| t.clone().all(|j| table::cells(&d.doc, j).len() <= 1));
    let t = in_table.is_some();
    let tables = Menu::new("Table")
        .item("Insert Table", "table:insert")
        .item(if t { "Convert to Text" } else { "Convert to Table" }, if t { "table:text" } else { "table:convert" })
        .separator()
        .item("Header Row", "table:header")
        .checked(header)
        .enabled(t)
        .separator()
        .item("Add Row Above", "table:row-above")
        .enabled(t)
        .item("Add Row Below", "table:row-below")
        .enabled(t)
        .item("Add Column Before", "table:column-before")
        .enabled(t)
        .item("Add Column After", "table:column-after")
        .enabled(t)
        .separator()
        .item("Delete Row", "table:delete-row")
        .enabled(t)
        .item("Delete Column", "table:delete-column")
        .enabled(t && !one_column)
        .item("Delete Table", "table:delete")
        .enabled(t)
        .separator()
        .item("Even Columns", "table:even")
        .enabled(t);
    let styled = d.mode.is_styled();
    let source = d.mode.is_source();
    let mut document = Menu::new("Document");
    if let Mode::Markdown(look) = &d.mode {
        document = document.item("Show Source", "source").key("/").checked(look.source).separator();
    }
    document = document
        .item("Wrap Lines", "wrap")
        .checked(d.doc.wrap)
        .item("Line Numbers", "line-numbers")
        .checked(source && d.line_numbers)
        .enabled(source)
        .item("Show Ruler", "ruler")
        .checked(d.ruler && d.doc.wrap && styled)
        .enabled(d.doc.wrap && styled)
        .item("Page View", "page-view")
        .checked(d.page_view && !source)
        .enabled(!source)
        .item("Show Toolbars", "tool-bars")
        .checked(d.tool_bars && styled)
        .enabled(styled)
        .separator()
        .submenu(language_menu(d))
        .separator()
        .item("Header & Footer…", "margins");
    // Markdown's own Paragraph menu: what its lines' marks make them.
    if matches!(d.mode, Mode::Markdown(_)) {
        let font = Menu::new("Font")
            .item("Bold", "bold")
            .key("b")
            .item("Italic", "italic")
            .key("i")
            .item("Strikeout", "strikeout")
            .item("Code", "md:code")
            .key("e")
            .separator()
            .item("Link", "md:link")
            .key("k");
        let mut kinds = Menu::new("Paragraph").item("Body", "md:body");
        for (label, command) in MD_HEADINGS {
            kinds = kinds.item(label, command);
        }
        let paragraph = kinds.separator().item("Quote", "md:quote").separator().item("Bulleted List", "list-bullet").item("Numbered List", "list-number").item("Task List", "md:tasks");
        return [file, edit, font, paragraph, document].map(|m| as_runs(m, d)).into();
    }
    if !styled {
        return [file, edit, document].map(|m| as_runs(m, d)).into();
    }
    // Styles and layout are saved with the file, so a read-only one
    // keeps its own (as Haiku's StyledEdit has it): `as_runs` greys
    // them.
    [file, edit, font, paragraph, tables, document].map(|m| as_runs(m, d)).into()
}

/// Document ▸ Language: what the text is shown as (styled, Markdown, or
/// source code in a language). A document with styles of its own stays
/// styled (they'd be lost), and so does a Rich Text file.
fn language_menu(d: &DocView) -> Menu {
    let plain = (!d.mode.is_styled() || d.doc.is_plain()) && !d.is_rich_text_file();
    let current = match &d.mode {
        Mode::Styled => "styled",
        Mode::Markdown(_) => "markdown",
        Mode::Code { code, .. } => code.language().id,
    };
    // (Rich Text once it has styles, or is a Rich Text file.)
    let first = if d.rich || (d.mode.is_styled() && !d.doc.is_plain()) { "Rich Text" } else { "Plain Text" };
    let mut menu = Menu::new("Language").item(first, "language:styled").checked(current == "styled").item("Markdown", "language:markdown").checked(current == "markdown").enabled(plain).separator();
    // (By the names they show under, not the ids the table is kept by.)
    let mut languages: Vec<_> = code::syntax::LANGUAGES.iter().collect();
    languages.sort_by_key(|l| l.name.to_lowercase());
    for l in languages {
        menu = menu.item(l.name, format!("language:{}", l.id)).checked(current == l.id).enabled(plain);
    }
    menu
}

/// The text's changes since, given to what follows them: source code's
/// syntax, a big Markdown document's lines.
fn sync_mode(mode: &mut Mode, doc: &mut Doc) {
    match mode {
        Mode::Code { code, .. } => {
            for e in doc.take_edits() {
                code.edit(&e);
            }
        }
        Mode::Markdown(look) => {
            for e in doc.take_edits() {
                look.edited(e.removed(), e.inserted().len());
            }
        }
        Mode::Styled => {}
    }
}

/// A Markdown document's look, editor, text and generation (for
/// `markdown::parse` to find them again).
fn markdown_of(d: &mut DocView) -> Option<(&mut markdown::Look, &mut Editor, &str, u64)> {
    match &mut d.mode {
        Mode::Markdown(look) => Some((look, &mut d.editor, d.doc.text(), d.doc.generation)),
        _ => None,
    }
}

/// A document's source code and text, if it's source code (for
/// `code::parse` to find them again).
fn code_of(d: &mut DocView) -> Option<(&mut Code, &str)> {
    match &mut d.mode {
        Mode::Code { code, .. } => Some((code, d.doc.text())),
        _ => None,
    }
}

/// `menu` with every item greyed that `DocView::run` would refuse now
/// (its submenus' too). An item's own condition (something selected, the
/// caret in a table) is the menu's; whether the document can take the
/// command at all is asked here, of the one function `run` asks.
fn as_runs(mut menu: Menu, d: &DocView) -> Menu {
    for item in &mut menu.items {
        match item {
            MenuItem::Action(a) => a.enabled &= d.may_run(&a.command),
            MenuItem::Submenu(m) => *m = as_runs(std::mem::take(m), d),
            MenuItem::Separator => {}
        }
    }
    menu
}

/// `menu` with every item (and its submenus') enabled only if `on`.
fn all_enabled(mut menu: Menu, on: bool) -> Menu {
    for item in &mut menu.items {
        match item {
            MenuItem::Action(a) => a.enabled &= on,
            MenuItem::Submenu(m) => *m = all_enabled(std::mem::take(m), on),
            MenuItem::Separator => {}
        }
    }
    menu
}

impl View for DocView {
    type Message = DocMsg;

    fn message(&mut self, message: DocMsg, cx: &mut Cx<Self>) {
        match message {
            DocMsg::Loaded(path, read_at, result) => {
                self.loaded(path, read_at, result, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            DocMsg::Saved(generation, path, result) => {
                self.saved(generation, path, result, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            DocMsg::Styles(path, looked_at, looked) => {
                self.styles_looked_at(path, looked_at, looked, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            DocMsg::OnDisk(paths) => {
                if self.path.as_ref().is_some_and(|p| paths.contains(p)) {
                    self.read_again_if_changed(cx);
                }
            }
            DocMsg::Picture(path, px, text, decoded) => {
                // (Chosen while the document could be changed. It can't
                // be now: the picture is left out.)
                if !self.editable() {
                    return;
                }
                let Some(px) = px else {
                    // (Pasted with its text: the text goes in instead, as
                    // a Paste of it would put it. An empty text is none,
                    // and the alert says why nothing went in.)
                    if let Some(text) = text.filter(|t| !t.is_empty()) {
                        return editor::paste_read(self, 0, ClipboardItem::new_string(text), cx);
                    }
                    return self.error(olo_kit::tr!("“{}” isn't a picture StyledEdit can read.", file_name(&path)), cx);
                };
                if let Some(image) = decoded {
                    self.pictures.borrow_mut().loaded(pictures::Loaded(path.clone(), Ok(image)));
                }
                let (width, height) = pictures::fit(px, PICTURE_ROOM.0, PICTURE_ROOM.1);
                let alt = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let sel = self.bytes();
                let pic = doc::Picture { path: path.to_string_lossy().into_owned(), width, height, alt };
                let change = self.doc.insert_picture(sel.clone(), pic, sel.clone());
                let after = sel.start + change.inserted;
                self.changed(change, after..after);
                cx.invalidate();
            }
            DocMsg::PictureLoaded(l) => {
                self.pictures.borrow_mut().loaded(l);
                self.editor.relayout();
                cx.invalidate();
            }
            DocMsg::Exported(path, result) => {
                if let Err(e) = result {
                    self.error(olo_kit::tr!("“{}” couldn't be written. {}", file_name(&path), e), cx);
                }
            }
            DocMsg::Printed(title, result) => {
                if let Err(e) = result {
                    self.error(olo_kit::tr!("“{}” couldn't be printed. {}", title, e), cx);
                }
            }
            DocMsg::Answered(id) => {
                // Only the answer of the panel that woke the window, so
                // each answer keeps its place in the window's queue.
                let Some(at) = self.panels.iter().position(|panel| panel.id == id) else { return };
                match self.panels.remove(at).answer.take() {
                    Some(Asked::File(purpose, path)) => self.chosen(purpose, path, cx),
                    Some(Asked::Print(choice)) => self.print_chosen(choice, cx),
                    None => {}
                }
            }
            DocMsg::Leave => self.leave(After::Close, cx),
            DocMsg::Close => cx.close_window(),
            DocMsg::Again(respell) => {
                if respell {
                    self.editor.respell();
                }
                cx.invalidate();
            }
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        // (Refused, it wasn't taken: an agent that asked hears so.)
        let may = self.may_run(command);
        self.run(command, cx);
        may
    }

    /// The window's close: asks about unsaved changes first.
    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        // (While a writer is out the window stays, with nothing unsaved
        // too: it closes when the file is written, and says so when it
        // couldn't be. An upgrade waits for the same answer.)
        if self.doc.edited() || self.saving() {
            self.leave(After::Close, cx);
            return false;
        }
        true
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.saving_said.store(false, Ordering::Relaxed);
        // The app hears that the document has closed before anything
        // below reaches it. A file chosen in Open that is this
        // document's own then opens in a new window. Told afterwards,
        // the app found the file open here, raised this window as it
        // went, and no window showed the file.
        to_hub(ToHub::Closed(self.id));
        // The window's panels close with it. Each box is marked before
        // its panel is asked to close, so the cancellation the closing
        // panel sends finds the window gone and changes nothing. An
        // answer that was waiting for the window is handled here. One
        // that comes later finds its box marked, and the panel's own
        // callback handles it. Both reach the app after the line above.
        for panel in self.panels.drain(..) {
            if let Some(asked) = panel.answer.gone() {
                asked.left_behind();
            }
            panel.window.close();
        }
    }

    /// The document, kept for an upgrade (unsaved work too).
    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        let d = self;
        let dirty = d.doc.edited() || d.path.is_none();
        serde_json::to_string(&SavedDoc {
            path: d.path.clone(),
            untitled: d.untitled,
            edited: dirty.then(|| (d.doc.text().to_owned(), d.doc.runs().to_vec())),
            paras: if dirty { d.doc.paras().to_vec() } else { Vec::new() },
            align: d.doc.align,
            wrap: d.doc.wrap,
            selection: (d.bytes().start, d.bytes().end),
            view: d.editor.view(),
            ruler: d.ruler,
            page_view: d.page_view,
            tool_bars: d.tool_bars,
            page: d.doc.page.clone(),
            mode: Some(d.mode.id()),
            styles_unreadable: d.styles_unreadable,
            line_numbers: d.line_numbers,
            rich: d.rich,
            copied_from: d.copied_from.clone(),
            unsaved: Some(d.doc.edited()),
            real_folder: d.real_folder.clone(),
            page_only_here: d.page_only_here,
            page_not_kept_said: d.page_not_kept_said,
        })
        .ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // The editor has the keyboard (else the window's frame does).
        self.editor.focus_handle().focus_if_none(cx);
        self.saving_said.store(self.saving(), Ordering::Relaxed);
        let p = theme::palette();
        let ink = style::c(p.document_text);
        let (menus, spelling) = {
            let common = self.shared.common();
            (doc_menus(&common, self, ink), common.spelling)
        };
        let styled = self.mode.is_styled();
        let source = self.mode.is_source();
        // (Styles are a styled document's: its tool bars and ruler too.)
        let bars = (self.tool_bars && styled).then(|| tool_bars(cx, self, &menus, ink));
        let bar = MenuBar::said(cx, menus, |v: &mut Self, _| doc_menus(&v.shared.common(), v, style::c(theme::palette().document_text)), olo_kit::menu::on_command, false);
        let editable = self.editable();
        // Markdown: the lines the selection is on show their marks.
        if let Mode::Markdown(look) = &mut self.mode {
            look.set_reveal(self.editor.selection());
        }
        // Source code (a big Markdown document): parsed on a worker as it
        // changes.
        match &mut self.mode {
            Mode::Code { code, .. } => code::parse(cx, code, self.doc.text(), code_of),
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                markdown::parse(cx, look, self.doc.text(), self.doc.generation, markdown_of);
            }
            Mode::Styled => {}
        }
        let options = editor::Options {
            editable,
            wrap: self.doc.wrap,
            align: if styled { self.doc.align.to_kit() } else { editor::Align::Left },
            justify: styled && self.doc.align == Align::Justify,
            margin: (m::TEXT_INSET, 4.0),
            background: Some(p.document_background),
            spelling: spelling && !source,
            // On the paper it prints on, with the margins it prints with.
            pages: (self.page_view && self.doc.wrap && !source).then(|| {
                let paper = olo_print::local_paper();
                editor::Pages { paper: (paper.width, paper.height), margin: pages::MARGIN, gap: PAGE_GAP }
            }),
            line_numbers: (source && self.line_numbers).then_some(markdown::CODE * 0.9),
        };
        // The ruler, over the text (when it wraps: the text is then the
        // view's width), showing the caret's paragraph's indents and tabs.
        let show_ruler = self.ruler && self.doc.wrap && styled;
        if show_ruler {
            // (Where the text was last drawn; drawn again when it moves.)
            let (origin, width) = self.editor.text_span().unwrap_or((m::TEXT_INSET, 400.0));
            let here = self.doc.para_index(self.editor.caret().min(self.doc.text().len()));
            let setting = self.doc.paras()[here].ruler();
            self.ruler_view.update(cx, |r, cx| r.set(&setting, origin, width, cx));
        }
        self.guide = self.ruler_view.read(cx).guide().filter(|_| show_ruler);
        let status = self.status();
        let body = editor::view(self, 0, options, cx);
        // Over the text: the header and footer on each sheet, as printed,
        // and where a marker held on the ruler goes.
        let overlay = cx
            .canvas(|d: &DocView, g, b| {
                let p = theme::palette();
                let (sheets, n) = d.editor.sheets();
                let ink = style::c(p.document_text).opacity(0.6);
                g.with_content_mask(Some(olo_kit::ContentMask { bounds: b }), |g| {
                    for (k, sheet) in sheets {
                        for (i, (text, y)) in pages::margin_lines(d.doc.page.as_ref(), *k, n).into_iter().enumerate() {
                            if text.trim().is_empty() {
                                continue;
                            }
                            let (x, align) = match i % 3 {
                                0 => (sheet.left() + px(pages::MARGIN), style::Align::Left),
                                1 => (sheet.center().x, style::Align::Center),
                                _ => (sheet.right() - px(pages::MARGIN), style::Align::Right),
                            };
                            // (Its baseline where print has it.)
                            let center = sheet.top() + px(y - pages::MARGIN_TEXT * style::CAP_HEIGHT / 2.0);
                            style::label(g, x, center, align, text, pages::MARGIN_TEXT, style::ui_font(FontWeight::NORMAL), ink);
                        }
                    }
                    if let Some(x) = d.guide {
                        style::vline(g, px(x), b.top(), b.bottom(), style::c(p.keyboard_navigation));
                    }
                });
            })
            .absolute()
            .inset_0();
        let status_line = canvas(move |g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline(g, b.left(), b.right(), b.top(), style::shade(&p, p.panel_background, 1.3));
            // Centred under the line along the top.
            let y = b.center().y + style::hairline(g) / 2.0;
            let at = style::label(g, b.left() + px(m::TIGHT + 2.0), y, style::Align::Left, status.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), style::c(p.panel_text));
            olo_kit::agent::record(g, olo_kit::agent::Node::label(status.clone(), at));
        })
        .w_full()
        .h(px(STATUS_H));
        // The side bar as tall as what's between the top one and the
        // status line.
        let (top, side) = match bars {
            Some((top, side)) => {
                let view = cx.viewport_size();
                let below = olo_kit::menu::BAR_HEIGHT + top.extent(f32::from(view.width)) + STATUS_H;
                let side = side.length(f32::from(view.height) - below);
                (Some(top), Some(side))
            }
            None => (None, None),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_drop(cx.listener(|d: &mut DocView, paths: &ExternalPaths, cx| d.dropped(paths.paths().to_vec(), cx)))
            .child(bar)
            .children(top)
            .child(
                div().flex_1().min_h_0().flex().children(side).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .children(show_ruler.then(|| div().w_full().h(px(ruler::HEIGHT)).child(&self.ruler_view)))
                        .child(div().flex_1().min_h_0().relative().child(body).child(overlay)),
                ),
            )
            .child(status_line)
            .into_any_element()
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Purpose {
    Open,
    /// Save under a chosen name, with what should follow once it is written.
    SaveAs(After),
    /// A formatted document (Markdown) in as a new one.
    Import,
    /// A copy in another format.
    Export(Format),
    /// A picture to put in.
    Picture,
}

/// What one of a document's panels answered.
enum Asked {
    /// A file panel: what it was for and the file chosen (None if it was
    /// cancelled).
    File(Purpose, Option<PathBuf>),
    /// The Print panel (None if it was cancelled).
    Print(Option<olo_print::panel::Choice>),
}

impl Asked {
    /// Handles an answer whose window has closed. A file to open or
    /// import goes to the app, which needs no document for it. A name
    /// chosen in Save As or Export gets an alert from the app that says
    /// the document closed, so the person who pressed Save knows that
    /// nothing was written. A picture has no document to go into, a
    /// closed document is not printed, and a cancelled panel chose
    /// nothing.
    fn left_behind(self) {
        match self {
            Asked::File(Purpose::Open, Some(path)) => to_hub(ToHub::Open(path)),
            Asked::File(Purpose::Import, Some(path)) => to_hub(ToHub::Import(path)),
            Asked::File(Purpose::SaveAs(_), Some(path)) => app_error(not_saved_closed_said(&file_name(&path))),
            Asked::File(Purpose::Export(_), Some(path)) => app_error(not_exported_said(&file_name(&path))),
            Asked::File(Purpose::Picture, _) | Asked::File(_, None) | Asked::Print(_) => {}
        }
    }
}

/// Where one panel's answer waits for the document's window. A panel
/// runs on a looper of its own, so its answer and the window's closing
/// can come in either order. The box makes sure the answer is handled
/// exactly once: by the window if it is still open when it takes the
/// panel's wake (`DocMsg::Answered`), otherwise without it
/// (`Asked::left_behind`). The mutex is held only inside `put`, `take`
/// and `gone`, and nothing is called while it is held.
#[derive(Clone, Default)]
struct AnswerBox(Arc<Mutex<Waiting>>);

#[derive(Default)]
enum Waiting {
    /// No answer yet, or the window has taken it.
    #[default]
    Nothing,
    Answer(Asked),
    /// The window has closed.
    Gone,
}

impl AnswerBox {
    /// The panel's side. Leaves the answer for the window, or returns it
    /// if the window has closed.
    fn put(&self, asked: Asked) -> Option<Asked> {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*waiting, Waiting::Gone) {
            return Some(asked);
        }
        *waiting = Waiting::Answer(asked);
        None
    }

    /// The window's side, when the panel wakes it: the answer, if one
    /// waits.
    fn take(&self) -> Option<Asked> {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::take(&mut *waiting) {
            Waiting::Answer(asked) => Some(asked),
            other => {
                *waiting = other;
                None
            }
        }
    }

    /// The window's side, as it closes. Marks the box so a later `put`
    /// returns its answer, and returns an answer that was waiting.
    fn gone(&self) -> Option<Asked> {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *waiting, Waiting::Gone) {
            Waiting::Answer(asked) => Some(asked),
            _ => None,
        }
    }
}

/// A panel a document has open.
struct Panel {
    id: u64,
    /// Its window, which closes with the document's.
    window: PanelWindow,
    answer: AnswerBox,
}

enum PanelWindow {
    File(WindowHandle<file_panel::PanelView>),
    Print(WindowHandle<olo_print::panel::kit::PrintView>),
}

impl PanelWindow {
    fn close(&self) {
        match self {
            PanelWindow::File(window) => window.close(),
            PanelWindow::Print(window) => window.close(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    Markdown,
    Html,
    Word,
    OpenDocument,
    Rtf,
    Pdf,
}

impl Format {
    fn extension(self) -> &'static str {
        match self {
            Format::Markdown => "md",
            Format::Html => "html",
            Format::Word => "docx",
            Format::OpenDocument => "odt",
            Format::Rtf => "rtf",
            Format::Pdf => "pdf",
        }
    }
}

/// The Find and Replace windows' settings, shared by every document.
#[derive(Default, Clone)]
struct Search {
    find: String,
    replace: String,
    case: bool,
    wrap: bool,
    backwards: bool,
    all: bool,
}

/// What every document's window reads and sets.
struct Common {
    search: Search,
    /// Misspelled words are underlined (Edit ▸ Check Spelling While
    /// Typing).
    spelling: bool,
    fonts: fonts::Fonts,
}

/// What the app and its windows (each on its own looper) share.
struct Shared {
    common: Mutex<Common>,
    /// New windows show the ruler (as the last one shown or hidden).
    ruler: AtomicBool,
    /// New windows show the tool bars (as the last one shown or hidden).
    tool_bars: AtomicBool,
    /// Each window's "a save is under way" (an upgrade waits for them).
    saving: Mutex<Vec<Weak<AtomicBool>>>,
}

impl Shared {
    fn common(&self) -> MutexGuard<'_, Common> {
        self.common.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A window open, as the app knows it.
struct Open {
    id: u64,
    path: Option<PathBuf>,
    window: WindowHandle<DocView>,
}

/// The app's looper: the windows open and the files they show, followed
/// as they change on disk.
struct Hub {
    docs: Vec<Open>,
    shared: Arc<Shared>,
    untitled: usize,
    /// The open documents' files, followed as they change: one changed
    /// by another program is read again if it has no unsaved changes here.
    watch: Option<olo_kit::watch::Watch>,
    next: u64,
    /// The tests' hold on the next import: its worker waits for their
    /// word before it reads the file, and tells them once its answer is
    /// on its way to the app.
    #[cfg(test)]
    held: Option<(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>)>,
}

#[derive(Serialize, Deserialize)]
struct SavedDoc {
    #[serde(with = "snapshot_path")]
    path: Option<PathBuf>,
    untitled: usize,
    /// Unsaved text and styles; None when the file holds it all.
    edited: Option<(String, Vec<Run>)>,
    /// The unsaved text's paragraphs.
    #[serde(default)]
    paras: Vec<doc::Para>,
    align: Align,
    wrap: bool,
    selection: (usize, usize),
    /// The editor's view ([`Editor::view`]).
    #[serde(default)]
    view: (usize, f32),
    #[serde(default = "shown")]
    ruler: bool,
    #[serde(default)]
    page: Option<doc::Page>,
    #[serde(default)]
    page_view: bool,
    #[serde(default = "shown")]
    tool_bars: bool,
    /// How it showed (`Mode::id`): None, as its kind has it.
    #[serde(default)]
    mode: Option<String>,
    /// Its file's stored styles couldn't be read, and the window said so.
    #[serde(default)]
    styles_unreadable: bool,
    #[serde(default = "shown")]
    line_numbers: bool,
    /// [`DocView::rich`].
    #[serde(default)]
    rich: bool,
    /// [`DocView::copied_from`].
    #[serde(default, with = "snapshot_path")]
    copied_from: Option<PathBuf>,
    /// Whether the document had changes not saved (a copy not yet
    /// changed has none: the file it came from holds it). Older builds
    /// kept no such fact: their untitled text comes back unsaved unless
    /// it is empty, as it did.
    #[serde(default)]
    unsaved: Option<bool>,
    /// [`DocView::real_folder`].
    #[serde(default, with = "snapshot_path")]
    real_folder: Option<PathBuf>,
    /// [`DocView::page_only_here`].
    #[serde(default)]
    page_only_here: bool,
    /// [`DocView::page_not_kept_said`].
    #[serde(default)]
    page_not_kept_said: bool,
}

/// A path in a window's snapshot, kept whole: as a string when it is
/// UTF-8, as older builds wrote it, else as its bytes. (JSON has no other
/// way to keep a name with other bytes in it, and a snapshot that can't
/// be written loses the window's unsaved work at an upgrade.)
mod snapshot_path {
    use std::{ffi::OsString, os::unix::ffi::OsStrExt as _, os::unix::ffi::OsStringExt as _, path::PathBuf};

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(path: &Option<PathBuf>, s: S) -> Result<S::Ok, S::Error> {
        match path.as_deref() {
            None => s.serialize_none(),
            Some(path) => match path.to_str() {
                Some(text) => s.serialize_some(text),
                None => s.serialize_some(path.as_os_str().as_bytes()),
            },
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Kept {
        Text(String),
        Bytes(Vec<u8>),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
        Ok(Option::<Kept>::deserialize(d)?.map(|kept| match kept {
            Kept::Text(text) => PathBuf::from(text),
            Kept::Bytes(bytes) => PathBuf::from(OsString::from_vec(bytes)),
        }))
    }
}

fn shown() -> bool {
    true
}

/// Pages `range` (from 1, inclusive) of `pages`, or all of them.
fn chosen(pages: Vec<olo_print::Page>, range: Option<(u32, u32)>) -> Vec<olo_print::Page> {
    match range {
        Some((a, b)) => pages.into_iter().skip(a.saturating_sub(1) as usize).take((b.saturating_sub(a) + 1) as usize).collect(),
        None => pages,
    }
}

/// What a look at a file found. Two looks that are equal saw the same
/// file, unchanged between them.
#[derive(Clone, Copy, Debug)]
enum Stamp {
    /// It is there: when it was last written, when anything of it last
    /// changed, and how long it is. (A document's styles are stored in
    /// its file's attributes, and a program that writes those alone
    /// moves only the second time.)
    There(std::time::SystemTime, (i64, i64), u64),
    /// Nothing is there: the system says so.
    Missing,
    /// It couldn't be looked at (a folder on the way can't be
    /// searched). Nothing is known of it, so this equals no look,
    /// another like it included.
    Unseen,
}

impl PartialEq for Stamp {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::There(written, changed, len), Self::There(w, c, l)) => (written, changed, len) == (w, c, l),
            (Self::Missing, Self::Missing) => true,
            _ => false,
        }
    }
}

/// Looks at `path`: there or missing, or the error where it couldn't be
/// looked at.
fn look(path: &Path) -> std::io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(path) {
        Ok(m) => Ok(Stamp::There(m.modified().unwrap_or(std::time::UNIX_EPOCH), (m.ctime(), m.ctime_nsec()), m.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Stamp::Missing),
        Err(e) => Err(e),
    }
}

/// `path` as a look finds it now.
fn stamp(path: &Path) -> Stamp {
    look(path).unwrap_or(Stamp::Unseen)
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn to_hub(message: ToHub) {
    olo_kit::proxy().send(message);
}

/// Says something went wrong, with no window to say it over.
fn app_error(message: String) {
    let _ = open_app_alert("StyledEdit", "warning", &message, &["OK"], |_| {});
}

impl Hub {
    fn new(shared: Arc<Shared>) -> Hub {
        Hub {
            docs: Vec::new(),
            shared,
            untitled: 0,
            watch: None,
            next: 0,
            #[cfg(test)]
            held: None,
        }
    }

    /// A new document: Markdown (File ▸ New, Deskbar's and Tracker's).
    fn new_doc(&mut self) {
        self.untitled += 1;
        let n = self.untitled;
        self.add_window(None, n, |d, _| d.set_mode(Mode::Markdown(markdown::Look::new(false))));
    }

    /// A new Rich Text document: styled, its Save proposing a .rtf.
    fn new_rich(&mut self) {
        self.untitled += 1;
        let n = self.untitled;
        self.add_window(None, n, |d, _| d.rich = true);
    }

    /// A window for a document (`setup` gives it its text, or starts its
    /// file's reading).
    fn add_window(&mut self, path: Option<PathBuf>, untitled: usize, setup: impl FnOnce(&mut DocView, &mut Cx<DocView>) + Send + 'static) {
        self.next += 1;
        let (id, shared, opened) = (self.next, self.shared.clone(), path.clone());
        let title = match &path {
            Some(p) => file_name(p),
            None => format!("Untitled {untitled}"),
        };
        let window = olo_kit::open_window(WindowOptions::new(title, 560.0, 440.0).min_size(280.0, 180.0).keep_size("document"), move |cx| {
            let mut d = DocView::new(id, shared, opened, untitled, cx);
            setup(&mut d, cx);
            d
        });
        self.docs.push(Open { id, path, window });
        self.follow_files();
    }

    /// Follow the open documents' files (as they are now).
    fn follow_files(&mut self) {
        let paths: Vec<PathBuf> = self.docs.iter().filter_map(|d| d.path.clone()).collect();
        match &self.watch {
            Some(w) => w.set(paths),
            None => self.watch = olo_kit::watch::watch(paths, |changed| to_hub(ToHub::OnDisk(changed.to_vec()))),
        }
    }

    fn open_file(&mut self, path: PathBuf) {
        // Word, OpenDocument and RTF aren't plain text: in as a new
        // document.
        if olo_richtext::format_of(&path).is_some() {
            return self.import(path);
        }
        self.docs.retain(|d| d.window.is_open());
        if let Some(d) = self.docs.iter().find(|d| d.path.as_ref() == Some(&path)) {
            olo_kit::raise(Some(&d.window));
            return;
        }
        // A folder (dropped, named): said so, no window opened for it.
        if path.is_dir() {
            return app_error(olo_kit::tr!("“{}” is a folder: StyledEdit opens files.", file_name(&path)));
        }
        let file = path.clone();
        self.add_window(Some(path), 0, move |d, cx| d.load(file, cx));
    }

    /// A formatted document read in (on a worker) as a new, untitled one:
    /// a copy, which Save never writes over what it came from without
    /// asking.
    ///
    /// The document, or the alert that the file couldn't be read, opens
    /// when the worker answers. StyledEdit expects that window from
    /// here (`olo_kit::expect_window`), so it runs on if its last
    /// document closes before the answer. Without it, an import chosen
    /// as the last document closed ended StyledEdit with nothing opened
    /// and nothing said.
    fn import(&mut self, path: PathBuf) {
        let expected = olo_kit::expect_window();
        #[cfg(test)]
        let held = self.held.take();
        std::thread::spawn(move || {
            #[cfg(test)]
            let told = held.map(|(held, told)| {
                wait_for_test(Some(held));
                told
            });
            let r = match olo_richtext::format_of(&path) {
                Some(_) => olo_richtext::read(&path).and_then(|doc| {
                    let page = convert::page_of(&doc);
                    let (text, runs, paras) = convert::from_rich(doc).map_err(|e| reason(&e))?;
                    // (Wrap Lines, kept beside a Rich Text file StyledEdit saved.)
                    Ok((text, runs, paras, page, !doc::is_rich_text(&path) || doc::wrap_at(&path)))
                }),
                None => std::fs::read(&path).map_err(|e| e.to_string()).map(|bytes| {
                    // (Its pictures from its own folder, through a link.)
                    let real = doc::real_place(&path).unwrap_or_else(|| path.clone());
                    let (text, runs, paras) = convert::from_markdown_in(&String::from_utf8_lossy(&bytes), real.parent());
                    (text, runs, paras, None, true)
                }),
            };
            to_hub(ToHub::Imported(path, Box::new(r), expected));
            #[cfg(test)]
            if let Some(told) = told {
                let _ = told.send(());
            }
        });
    }

    fn handle_args(&mut self, args: &[String], cwd: Option<&Path>) {
        let mut opened = false;
        for a in args.iter().filter(|a| !a.starts_with("--")) {
            let p = PathBuf::from(a);
            let p = match (p.is_absolute(), cwd) {
                (false, Some(cwd)) => cwd.join(p),
                _ => p,
            };
            self.open_file(p);
            opened = true;
        }
        self.docs.retain(|d| d.window.is_open());
        // Tracker's New Window: always a new document.
        if !opened && args.iter().any(|a| a == "--new-window") {
            self.new_doc();
        } else if !opened {
            match self.docs.first() {
                Some(d) if args.is_empty() => olo_kit::raise_app(&d.window),
                Some(d) => {
                    olo_kit::raise(Some(&d.window));
                }
                None => self.new_doc(),
            }
        }
    }

    fn tell_all(&mut self, message: impl Fn() -> DocMsg) {
        self.docs.retain(|d| d.window.is_open());
        for d in &self.docs {
            d.window.messenger().send(message());
        }
    }

    fn message(&mut self, message: Box<dyn std::any::Any + Send>) {
        let message = match message.downcast::<Launch>() {
            Ok(launch) => return self.handle_args(&launch.args, launch.cwd.as_deref()),
            Err(m) => m,
        };
        let Ok(msg) = message.downcast::<ToHub>() else { return };
        match *msg {
            ToHub::Fonts(fonts::Event::Families(f)) => {
                let mut common = self.shared.common();
                common.fonts.groups = family_groups(&f);
                common.fonts.families = f;
                drop(common);
                self.tell_all(|| DocMsg::Again(false));
            }
            ToHub::Open(path) => self.open_file(path),
            ToHub::New => self.new_doc(),
            ToHub::NewRich => self.new_rich(),
            ToHub::Import(path) => self.import(path),
            ToHub::Imported(path, result, expected) => {
                match *result {
                    Ok((text, runs, paras, page, wrap)) => {
                        self.untitled += 1;
                        let n = self.untitled;
                        // A Word, OpenDocument or Rich Text file opened is
                        // a copy: unsaved from its first edit, since until
                        // then the file it came from holds it.
                        let copy = olo_richtext::format_of(&path).is_some().then_some(path.clone());
                        self.add_window(None, n, move |d, _| {
                            let mut doc = Doc::with_paras(text, Some(runs), Some(paras));
                            doc.page = page;
                            doc.wrap = wrap;
                            match copy {
                                Some(source) => {
                                    d.rich = true;
                                    d.copied_from = Some(source);
                                }
                                // A Markdown file read in: not saved anywhere yet.
                                None => doc.saved_generation = 0,
                            }
                            d.reset(doc, 0..0);
                        });
                    }
                    Err(e) => app_error(olo_kit::tr!("“{}” couldn't be imported. {}", file_name(&path), e)),
                }
                // The document or the alert is asked for, and counts
                // itself from here.
                drop(expected);
            }
            ToHub::Showing(id, path) => {
                if let Some(d) = self.docs.iter_mut().find(|d| d.id == id) {
                    d.path = path;
                }
                self.follow_files();
            }
            // A file that couldn't be read: said (first: the app stays
            // for it), and its window goes.
            ToHub::Failed(id, message) => {
                app_error(message);
                if let Some(d) = self.docs.iter().find(|d| d.id == id) {
                    d.window.messenger().send(DocMsg::Close);
                }
            }
            ToHub::Closed(id) => {
                self.docs.retain(|d| d.id != id);
                self.follow_files();
            }
            ToHub::OnDisk(paths) => self.tell_all(|| DocMsg::OnDisk(paths.clone())),
            ToHub::Again(respell) => self.tell_all(|| DocMsg::Again(respell)),
            ToHub::Quit => self.tell_all(|| DocMsg::Leave),
            #[cfg(test)]
            ToHub::Test(f) => f(self),
        }
    }

    fn restore(&mut self, docs: Vec<SavedDoc>) {
        for s in docs {
            self.untitled = self.untitled.max(s.untitled);
            match s.edited {
                Some((text, runs)) => {
                    let path = s.path.clone();
                    self.add_window(s.path, s.untitled, move |d, cx| {
                        d.ruler = s.ruler;
                        d.page_view = s.page_view;
                        d.tool_bars = s.tool_bars;
                        d.line_numbers = s.line_numbers;
                        d.rich = s.rich;
                        d.copied_from = s.copied_from;
                        d.real_folder = s.real_folder;
                        d.page_only_here = s.page_only_here;
                        d.page_not_kept_said = s.page_not_kept_said;
                        let styled = runs.iter().any(|r| r.style != Style::default()) || !s.paras.is_empty();
                        d.mode = s.mode.as_deref().and_then(|m| Mode::named(m, &text)).unwrap_or_else(|| Mode::for_file(path.as_deref().unwrap_or(Path::new("")), &text, styled));
                        let mut doc = Doc::with_paras(text, Some(runs), Some(s.paras).filter(|p| !p.is_empty()));
                        doc.align = s.align;
                        doc.wrap = s.wrap;
                        doc.page = s.page;
                        // Unsaved work stays unsaved (an empty new one is
                        // clean, and so is a copy not yet changed).
                        if s.unsaved.unwrap_or(!(doc.text().is_empty() && path.is_none())) {
                            doc.saved_generation = 0;
                        }
                        d.reset(doc, s.selection.0..s.selection.1);
                        d.editor.set_view(d.doc.text(), s.view);
                        // Its file isn't read, so its styles are looked
                        // at: a window never comes back able to write a
                        // file whose styles it couldn't read. (As it was
                        // meanwhile, and said only if that is news.)
                        d.styles_unreadable = s.styles_unreadable;
                        d.read_only = s.styles_unreadable;
                        d.check_styles(cx);
                    });
                }
                None => {
                    let Some(path) = s.path else { continue };
                    let file = path.clone();
                    self.add_window(Some(path), s.untitled, move |d, cx| {
                        d.ruler = s.ruler;
                        d.page_view = s.page_view;
                        d.tool_bars = s.tool_bars;
                        d.line_numbers = s.line_numbers;
                        d.rich = s.rich;
                        // (As it showed; its text, read, decides the rest.)
                        if let Some(m) = s.mode.as_deref().and_then(|m| Mode::named(m, "")) {
                            d.mode = m;
                        }
                        d.restore = Some((s.selection.0..s.selection.1, s.view));
                        // (Said before the upgrade: not again.)
                        d.styles_unreadable = s.styles_unreadable;
                        d.page_not_kept_said = s.page_not_kept_said;
                        // A header and footer its file couldn't keep
                        // come back in it, unless the file has its own
                        // by now.
                        if s.page_only_here {
                            d.page_to_restore = s.page;
                        }
                        d.load(file, cx);
                    });
                }
            }
        }
    }
}

/// The misspelled word last right-clicked: where it is in the text, what
/// it says, and what it might be.
struct Misspelled {
    at: Range<usize>,
    word: String,
    guesses: Vec<String>,
}

/// The commands a document takes whether or not it can be changed:
/// they open, print or leave it, look in it or copy from it. (With
/// `export:`, and Save and Save As, which `DocView::may_run` knows by
/// name.) Every other command needs a document that can be changed:
/// what changes it, and how it is laid out and shown (Wrap Lines, Page
/// View, the ruler), which a read-only document keeps as its file has
/// them.
const ANY_DOCUMENT: [&str; 17] = [
    "new",
    "new-rich",
    "open",
    "import",
    "print",
    "close",
    "quit",
    "revert",
    olo_kit::tracker::COMMAND,
    "find",
    "find-again",
    "find-previous",
    "find-selection",
    "spelling",
    "copy",
    "select-all",
    "open-link",
];

/// Alert text shown when a name chosen in Save As couldn't be written
/// because the window was busy with the document's file. It names
/// nothing to do in the window, which a Close that followed the writer
/// can have closed before the alert is read.
fn not_saved_while_busy_said(name: &str) -> String {
    let why = olo_kit::words::tr("StyledEdit was still reading or saving the document, so the copy wasn’t saved.");
    olo_kit::tr!("“{}” couldn't be saved. {}", name, why).to_string()
}

/// Alert text shown when a name chosen in Save As reached a document
/// whose window had closed.
fn not_saved_closed_said(name: &str) -> String {
    let why = olo_kit::words::tr("The document closed before the copy could be saved.");
    olo_kit::tr!("“{}” couldn't be saved. {}", name, why).to_string()
}

/// Alert text shown when a name chosen in Save As reached a window
/// whose file couldn't be read and which waits to be closed. The read
/// that failed can be the first, with nothing in the window, or a later
/// one (Revert, a file changed on disk), with the text the window had
/// still in it. The sentence is true of both.
fn not_saved_unread_said(name: &str) -> String {
    let why = olo_kit::words::tr("The document’s file couldn’t be read, so the copy wasn’t saved.");
    olo_kit::tr!("“{}” couldn't be saved. {}", name, why).to_string()
}

/// Alert text shown when a name chosen in an Export panel couldn't be
/// written because the window was reading the document's file or had
/// closed.
fn not_exported_said(name: &str) -> String {
    let why = olo_kit::words::tr("StyledEdit was still reading the document, or its window closed, so nothing was exported.");
    olo_kit::tr!("“{}” couldn't be written. {}", name, why).to_string()
}

/// Alert text shown when a name chosen in an Export panel reached a
/// window whose file couldn't be read, on the first read or a later
/// one. That window can still be open.
fn not_exported_unread_said(name: &str) -> String {
    let why = olo_kit::words::tr("The document’s file couldn’t be read, so nothing was exported.");
    olo_kit::tr!("“{}” couldn't be written. {}", name, why).to_string()
}

/// A worker the tests hold before it touches the file waits for their
/// word, or for them to give up (no test waits this long).
#[cfg(test)]
fn wait_for_test(held: Option<std::sync::mpsc::Receiver<()>>) {
    if let Some(held) = held {
        let _ = held.recv_timeout(std::time::Duration::from_secs(75));
    }
}

/// What a window says when a save's styles can't be kept on the disk:
/// what happened, then what it means and what to do.
fn styles_not_kept_said(name: &str) -> String {
    format!(
        "{}\n\n{}",
        olo_kit::tr!("“{}” can’t be saved here with its styles.", name),
        olo_kit::words::tr(
            "This disk can’t hold the document’s fonts, colours and pictures, so nothing was saved. To keep them, choose File ▸ Export for a format such as OpenDocument, or save the document on another disk."
        )
    )
}

/// After a save that couldn't keep the header and footer of the
/// document named `name` beside its file.
fn page_not_kept_said(name: &str) -> String {
    format!(
        "{}\n\n{}",
        olo_kit::words::tr("The header and footer weren’t saved"),
        olo_kit::tr!("This disk can’t keep them with “{}”. The text was saved, and the header and footer stay in this window. To keep them, save the document as Rich Text or on another disk.", name)
    )
}

/// Why a save as Rich Text wrote nothing: the pictures named couldn't
/// be read.
fn pictures_unread_said(unread: &[String]) -> String {
    match unread {
        [one] => olo_kit::tr!("The picture “{}” can’t be read. Put its file back or remove it from the document, then save again.", one),
        many => olo_kit::words::count(
            many.len() as u64,
            "1 picture in this document can’t be read. Put its file back or remove it from the document, then save again.",
            "{n} pictures in this document can’t be read. Put their files back or remove them from the document, then save again.",
        ),
    }
}

/// Why a document couldn't be opened or read in, after the sentence that
/// says so: in StyledEdit's words when its pictures couldn't be stored
/// (`pictures::NotStored`), else the system's.
fn reason(e: &std::io::Error) -> String {
    let Some(pictures::NotStored(e)) = e.get_ref().and_then(|e| e.downcast_ref::<pictures::NotStored>()) else { return e.to_string() };
    match e.kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => olo_kit::tr!("Its pictures couldn’t be stored. Free some space in your home folder, then open it again.").to_owned(),
        _ => olo_kit::tr!("Its pictures couldn’t be stored. {}", e),
    }
}

/// The document written as a Rich Text file at `path`, its header and
/// footer inside it, and every picture in it: when one can't be read,
/// nothing is written, and the error says which. On a worker.
fn save_rich_text(path: &Path, text: &str, runs: &[Run], paras: &[doc::Para], align: Align, wrap: bool, page: Option<&doc::Page>) -> std::io::Result<doc::Written> {
    let rich = convert::to_rich_whole(text, runs, paras, align).map_err(|unread| std::io::Error::other(PicturesUnread(unread)))?;
    let bytes = olo_richtext::write_rtf(&convert::with_page(rich, page)).map_err(std::io::Error::other)?;
    doc::save_rich(path, &bytes, wrap)?;
    Ok(doc::Written { page_kept: true })
}

/// The file names of a document's pictures that couldn't be read for a
/// save as Rich Text.
#[derive(Debug)]
struct PicturesUnread(Vec<String>);

impl std::fmt::Display for PicturesUnread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&pictures_unread_said(&self.0))
    }
}

impl std::error::Error for PicturesUnread {}

/// What a window says when the styles its file stores can't be read.
fn styles_unreadable_said(name: &str) -> String {
    format!(
        "{}\n\n{}",
        olo_kit::tr!("The styles of “{}” couldn’t be read.", name),
        olo_kit::words::tr("They are incomplete or damaged, so the document is shown as plain text and can’t be changed here. To work on it, choose File ▸ Save As… and save a copy.")
    )
}

/// What the document's window does with its file, its panels and its
/// tool windows.
impl DocView {
    fn error(&self, message: String, cx: &mut Cx<Self>) {
        let _ = open_alert(cx, "StyledEdit", "warning", &message, &["OK"], |_, _| {});
    }

    /// Reads `path` (on a worker) as this window's document.
    fn load(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        // One reader, and none beside a writer. A read asked for while
        // one is under way (Revert, confirmed twice) is served by it,
        // and it reads again if the file has changed since it began.
        if self.work != Work::Idle {
            return;
        }
        self.work = Work::Reading(path.clone());
        // (Read whole, the file says how its styles are. An answer still
        // on its way about them is for the document this one replaces.)
        self.checking_styles = false;
        cx.invalidate();
        let to = cx.messenger();
        #[cfg(test)]
        let held = self.held.take();
        std::thread::spawn(move || {
            #[cfg(test)]
            wait_for_test(held);
            // (The stamp first: a change made while the file is read,
            // or after, then shows as another. A file that can't be
            // looked at isn't read: nothing read from it could be told
            // from a later version.)
            let (read_at, r) = match look(&path) {
                Ok(seen) => (seen, doc::load(&path).map(Box::new)),
                Err(e) => (Stamp::Unseen, Err(e)),
            };
            to.send(DocMsg::Loaded(path, read_at, r));
        });
    }

    /// The file was written by another program (not our own save): read
    /// again if it has another stamp than what the window shows and
    /// nothing here is unsaved, keeping the place in the text.
    fn read_again_if_changed(&mut self, cx: &mut Cx<Self>) {
        let Some(path) = self.path.clone() else { return };
        let now = stamp(&path);
        // (Gone, the window keeps what it shows: a save makes the file
        // again. One that can't be looked at equals nothing, so it is
        // read, and that read says it couldn't be opened.)
        if now == Stamp::Missing || now == self.on_disk || self.doc.edited() || self.work != Work::Idle {
            return;
        }
        self.restore = Some((self.editor.selection(), self.editor.view()));
        self.load(path, cx);
    }

    fn loaded(&mut self, path: PathBuf, read_at: Stamp, result: std::io::Result<Box<doc::Loaded>>, cx: &mut Cx<Self>) {
        // (The answer of the read that is under way, and of no other.)
        if self.work != Work::Reading(path.clone()) || self.path.as_ref() != Some(&path) {
            return;
        }
        self.work = Work::Idle;
        cx.invalidate();
        match result {
            Ok(l) => {
                // How it shows: by its kind (Markdown and code as they
                // were, when it's read again). A file with a Rich Text
                // name is Rich Text, whatever another program put there.
                let styled = l.runs.is_some() || l.paras.is_some() || doc::is_rich_text(&path);
                self.mode = match (std::mem::replace(&mut self.mode, Mode::Styled), Mode::for_file(&path, &l.text, styled)) {
                    (Mode::Markdown(old), Mode::Markdown(_)) => Mode::Markdown(markdown::Look::new(old.source)),
                    (Mode::Code { code, .. }, _) if !styled => Mode::code(code.language(), &l.text),
                    (_, m) => m,
                };
                let mut doc = Doc::with_paras(l.text, l.runs, l.paras);
                doc.align = l.align;
                doc.wrap = l.wrap;
                doc.page = l.page;
                // (Restored after an upgrade with a header and footer its
                // file couldn't keep: they are back, if it has none.)
                self.page_only_here = false;
                if let Some(page) = self.page_to_restore.take()
                    && doc.page.is_none()
                {
                    doc.page = Some(page);
                    self.page_only_here = true;
                }
                let (select, view) = self.restore.take().unwrap_or_default();
                self.reset(doc, select);
                self.editor.set_view(self.doc.text(), view);
                self.latin1 = l.latin1;
                self.read_only = l.read_only;
                self.real_folder = l.real.as_deref().and_then(Path::parent).map(Path::to_path_buf);
                // A Rich Text file read as it is (Save proposes its own
                // name, and the Language menu calls it Rich Text).
                if self.mode.is_styled() && doc::is_rich_text(&path) {
                    self.rich = true;
                }
                // The stamp of what was read, not of the file as it is
                // by now: a change since (changes during a read aren't
                // told) is another version, read next.
                self.on_disk = read_at;
                self.set_styles_unreadable(l.styles_unreadable, cx);
                self.read_again_if_changed(cx);
            }
            // Nothing was there when the worker read. That answer is as
            // old as any read's, so the window looks again now.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match look(&path) {
                // Still nothing: a new file, made on the first save.
                // (Nothing is left then of styles that couldn't be
                // read: a window restored over a file that has gone
                // doesn't go on saying so.)
                Ok(Stamp::Missing) => {
                    self.on_disk = Stamp::Missing;
                    if std::mem::take(&mut self.styles_unreadable) {
                        self.read_only = false;
                    }
                }
                // A file is there by now, put there while the answer
                // was on its way (when changes aren't followed): that
                // file is read. (Straight away, whatever the window
                // holds: the read was asked for, and nothing could be
                // typed since.)
                Ok(_) => self.load(path, cx),
                Err(e) => self.cant_open(&path, &e),
            },
            Err(e) => self.cant_open(&path, &e),
        }
    }

    /// The file couldn't be opened (a folder on the way that can't be
    /// searched, a file that can't be read), which is not a file that
    /// isn't there: the window says so and closes. What it shows isn't
    /// the file, so until it has closed nothing here can be changed or
    /// written to it.
    fn cant_open(&mut self, path: &Path, e: &std::io::Error) {
        // The app closes the window on a later turn. Until then, start no
        // reader or writer; a name chosen in an already-open Save As or
        // Export panel is refused with an alert that says the file
        // couldn't be read.
        self.work = Work::Closing;
        self.read_only = true;
        to_hub(ToHub::Failed(self.id, olo_kit::tr!("“{}” couldn't be opened. {}", file_name(path), reason(e))));
    }

    /// The file's stored styles can't be read (or, false, can): the
    /// document can't be changed here while they can't, and the window
    /// says why, once. Whichever way the document came in: opened, read
    /// again after another program wrote its file, or restored.
    fn set_styles_unreadable(&mut self, unreadable: bool, cx: &mut Cx<Self>) {
        let was = std::mem::replace(&mut self.styles_unreadable, unreadable);
        if unreadable {
            self.read_only = true;
        }
        cx.invalidate();
        if unreadable && !was {
            let name = self.path.as_deref().map(file_name).unwrap_or_default();
            self.error(styles_unreadable_said(&name), cx);
        }
    }

    /// A restored window's file was looked at: `looked` is what its
    /// styles were when the file was as `looked_at` says.
    fn styles_looked_at(&mut self, path: PathBuf, looked_at: Stamp, looked: std::io::Result<bool>, cx: &mut Cx<Self>) {
        if !self.checking_styles || self.path.as_ref() != Some(&path) {
            return;
        }
        // The answer is as old as the worker's look, and changes to the
        // file aren't followed under unsaved work, so the window looks
        // again now and goes by both.
        let looked = match look(&path) {
            Ok(now) if now == looked_at => looked,
            // The file has changed since: its styles are looked at
            // again. The window stays as it is meanwhile, its text
            // untouched and its Save asking where.
            Ok(_) => return self.check_styles(cx),
            // It can't be looked at now, so the answer can't be
            // checked: as for a look that failed.
            Err(e) => Err(e),
        };
        self.checking_styles = false;
        match looked {
            Ok(unreadable) => {
                // (Such a window is read-only for its styles alone:
                // readable now, it can be changed again.)
                if self.styles_unreadable && !unreadable {
                    self.read_only = false;
                }
                self.set_styles_unreadable(unreadable, cx);
            }
            // The file is there and couldn't be looked at, so nothing
            // says its styles can be read. The window treats it as a
            // file it may not write, and keeps what it knew of the
            // styles.
            Err(_) => {
                self.read_only = true;
                cx.invalidate();
            }
        }
    }

    /// Tells the tests waiting on this window's workers, once the last
    /// has answered: no file is being read, no styles are being looked
    /// at and no save is under way.
    #[cfg(test)]
    fn tell_rest(&mut self) {
        if !(self.loading() || self.checking_styles || self.saving()) {
            for waiting in self.at_rest.drain(..) {
                let _ = waiting.send(());
            }
        }
    }

    /// Looks at the styles this window's file stores (on a worker), for
    /// a window restored with unsaved changes.
    fn check_styles(&mut self, cx: &mut Cx<Self>) {
        let Some(path) = self.path.clone() else { return };
        self.checking_styles = true;
        let to = cx.messenger();
        std::thread::spawn(move || {
            // (The stamp first, as a read takes it.)
            let (looked_at, looked) = match look(&path) {
                Ok(seen) => (seen, doc::styles_unreadable(&path)),
                Err(e) => (Stamp::Unseen, Err(e)),
            };
            to.send(DocMsg::Styles(path, looked_at, looked));
        });
    }

    /// Write the document to `to` (its own file when None, or ask where).
    fn save(&mut self, to: Option<PathBuf>, after: After, cx: &mut Cx<Self>) {
        // One writer at a time, and none beside a reader.
        match (&self.work, &to) {
            (Work::Idle, _) => {}
            // A name chosen in Save As once the file couldn't be read:
            // what the window holds isn't the file (nothing, or the text
            // from before a read that failed), so no copy is written,
            // and StyledEdit says the file couldn't be read.
            (Work::Closing, Some(name)) => return app_error(not_saved_unread_said(&file_name(name))),
            // A name chosen in Save As while the window reads or writes
            // isn't written: what it holds is about to be replaced, or
            // a writer is out that could finish after this one. The
            // person pressed Save, so StyledEdit says so, in an alert of
            // the app's own: the window can close before an alert of its
            // own is read (a Close that follows the writer).
            (_, Some(name)) => return app_error(not_saved_while_busy_said(&file_name(name))),
            // A Save beside a writer leaves what was to follow it
            // (closing, reverting) with that writer, whose answer asks
            // again when the document has changed since.
            (Work::Writing { .. }, None) => {
                self.writer_takes(after);
                return;
            }
            // Nothing is written while the file is being read, or once
            // it couldn't be opened.
            (Work::Reading(_) | Work::Closing, None) => return,
        }
        // Its own file, unless it may not be written: a read-only one,
        // or one whose styles a restored window hasn't looked at yet.
        // Then it asks where, and what was to follow goes with the
        // panel's answer.
        let Some(path) = to.or_else(|| self.path.clone().filter(|_| !self.read_only && !self.checking_styles)) else {
            return self.ask_panel(Purpose::SaveAs(after), cx);
        };
        // (Source code and Markdown are their text alone. A styled
        // document under a Rich Text name is written as Rich Text.)
        let d = &*self;
        let styled = d.mode.is_styled();
        let rich_text = styled && doc::is_rich_text(&path);
        let (text, runs, paras, align, wrap, page, generation) = (
            d.doc.text().to_owned(),
            if styled { d.doc.runs().to_vec() } else { Vec::new() },
            if styled { d.doc.paras().to_vec() } else { Vec::new() },
            if styled { d.doc.align } else { Align::Left },
            d.doc.wrap,
            d.doc.page.clone(),
            d.doc.generation,
        );
        self.work = Work::Writing { to: path.clone(), generation, after };
        self.saving_said.store(true, Ordering::Relaxed);
        cx.invalidate();
        let to = cx.messenger();
        #[cfg(test)]
        let held = self.held.take();
        std::thread::spawn(move || {
            #[cfg(test)]
            wait_for_test(held);
            let r = match rich_text {
                true => save_rich_text(&path, &text, &runs, &paras, align, wrap, page.as_ref()),
                false => doc::save(&path, &text, &runs, &paras, align, wrap, page.as_ref()),
            };
            to.send(DocMsg::Saved(generation, path, r));
        });
    }

    fn saved(&mut self, generation: u64, path: PathBuf, result: std::io::Result<doc::Written>, cx: &mut Cx<Self>) {
        // (The answer of the writer that is out, and of no other.)
        let after = match &self.work {
            Work::Writing { to, generation: written, after } if *to == path && *written == generation => *after,
            _ => return,
        };
        self.work = Work::Idle;
        self.saving_said.store(false, Ordering::Relaxed);
        cx.invalidate();
        match result {
            Ok(written) => {
                self.on_disk = stamp(&path);
                // (Written whole: whatever its styles were, the file now
                // holds what the window shows.)
                if std::mem::take(&mut self.styles_unreadable) {
                    self.read_only = false;
                }
                self.checking_styles = false;
                if self.path.as_ref() != Some(&path) {
                    self.path = Some(path.clone());
                    self.read_only = false;
                    // (A file of its own now, read from where it is.)
                    self.copied_from = None;
                    self.real_folder = None;
                    self.set_title(cx);
                    // Plain text saved as Markdown or code shows as that
                    // now. (Under a Rich Text name it stays Rich Text,
                    // whatever its first line looks like.)
                    if self.mode.is_styled() && self.doc.is_plain() && !doc::is_rich_text(&path) {
                        let mode = Mode::for_file(&path, self.doc.text(), false);
                        if !mode.is_styled() {
                            self.set_mode(mode);
                        }
                    }
                }
                self.latin1 = false;
                self.doc.saved_generation = generation;
                if self.mode.is_styled() && doc::is_rich_text(&path) {
                    self.rich = true;
                }
                to_hub(ToHub::Showing(self.id, self.path.clone()));
                self.page_only_here = !written.page_kept;
                // The file's disk couldn't keep the header and footer
                // beside it: the text is saved, and that is said once in
                // this window. What was to follow (closing, reverting,
                // a Quit) stops there: the window stays, with them in
                // it, for the person to read why. The next Close closes.
                if !written.page_kept && !std::mem::replace(&mut self.page_not_kept_said, true) {
                    self.error(page_not_kept_said(&file_name(&path)), cx);
                } else if after != After::Nothing {
                    // What was to follow the save goes by the document as
                    // it is now. Changed while the worker wrote it (a
                    // letter typed, a picture that arrived), it is unsaved
                    // again, and `leave` asks about those changes before
                    // it lets them go.
                    self.leave(after, cx);
                }
            }
            // The disk can't keep the styles: nothing was written, and
            // the document is as unsaved as it was.
            Err(e) if doc::style_error(&e) => self.error(styles_not_kept_said(&file_name(&path)), cx),
            // (A picture a save as Rich Text couldn't read says which.)
            Err(e) => self.error(olo_kit::tr!("“{}” couldn't be saved. {}", file_name(&path), e), cx),
        }
    }

    /// Close or revert, asking about unsaved changes.
    fn leave(&mut self, after: After, cx: &mut Cx<Self>) {
        // While a writer is out the window waits for its answer, asked
        // or not: the writer takes what was to follow, and `saved` comes
        // back here when it has written.
        if self.writer_takes(after) {
            return;
        }
        if !self.doc.edited() {
            return self.finish(after, cx);
        }
        if self.asking {
            return cx.activate_window();
        }
        let title = self.title();
        let doing = match after {
            After::Revert => olo_kit::widgets::Leaving::Reverting,
            _ => olo_kit::widgets::Leaving::Closing,
        };
        self.asking = true;
        let asked = self.path.clone();
        let doc = cx.view_ref();
        let _ = ask_to_save(cx, "StyledEdit", &title, doing, move |choice, cx| {
            let (choice, asked) = (*choice, asked.clone());
            doc.update(cx, move |d, cx| d.unsaved_answered(asked, after, choice, cx));
        });
    }

    /// Handles the save prompt before `after`, asked when the document's
    /// file was `asked`. If the document was saved under another name
    /// since, it is no longer the same document, so the answer is dropped.
    fn unsaved_answered(&mut self, asked: Option<PathBuf>, after: After, choice: Option<Unsaved>, cx: &mut Cx<Self>) {
        self.asking = false;
        if self.path != asked {
            return;
        }
        match choice {
            Some(Unsaved::DontSave) => self.finish(after, cx),
            Some(Unsaved::Save) => self.save(None, after, cx),
            None => {}
        }
    }

    /// Handles Revert to Saved confirmation for the document whose file was
    /// `asked`. Dropped, like `unsaved_answered`, if the path changed since.
    fn revert_confirmed(&mut self, asked: Option<PathBuf>, cx: &mut Cx<Self>) {
        if self.path == asked {
            self.finish(After::Revert, cx);
        }
    }

    fn finish(&mut self, after: After, cx: &mut Cx<Self>) {
        // Never close or revert while a writer is running: Don't Save and a
        // confirmed Revert wait for its result, like closing does.
        if self.writer_takes(after) {
            return;
        }
        match after {
            After::Nothing => {}
            // (The app hears as the window goes: `window_closing`.)
            After::Close => cx.close_window(),
            After::Revert => {
                if let Some(p) = self.path.clone() {
                    self.load(p, cx);
                }
            }
        }
    }

    /// A box for the answer of a panel this window is about to open, with
    /// the panel's id and the callback to give the panel. The callback
    /// runs on the panel's looper: it leaves the answer in the box and
    /// wakes the window, naming the panel. If the window has closed, it
    /// handles the answer itself (`Asked::left_behind`), after `put` has
    /// released the box.
    fn panel_answer(&mut self, cx: &mut Cx<Self>) -> (u64, AnswerBox, impl FnOnce(Asked) + Send + 'static) {
        self.last_panel += 1;
        let (id, answer, to) = (self.last_panel, AnswerBox::default(), cx.messenger());
        let boxed = answer.clone();
        (id, answer, move |asked| match boxed.put(asked) {
            Some(asked) => asked.left_behind(),
            None => {
                to.send(DocMsg::Answered(id));
            }
        })
    }

    /// A file panel for this document: what's chosen comes back to it
    /// (`DocMsg::Answered`, then `chosen`).
    fn ask_panel(&mut self, purpose: Purpose, cx: &mut Cx<Self>) {
        let title = self.title();
        let dir = self.path.as_deref().and_then(Path::parent).map_or_else(home, Path::to_path_buf);
        let (name, panel) = match purpose {
            Purpose::Open => ("Open", FilePanel::open(dir)),
            Purpose::SaveAs(_) => ("Save As", {
                let (dir, proposed) = self.proposed();
                FilePanel::save(dir, proposed)
            }),
            Purpose::Import => (
                "Import",
                FilePanel::open(dir).filters(
                    vec![
                        Filter::new("All Documents").glob("*.md").glob("*.markdown").glob("*.mdown").glob("*.docx").glob("*.odt").glob("*.rtf").mime("text/markdown").mime("text/rtf"),
                        Filter::new("Markdown").glob("*.md").glob("*.markdown").glob("*.mdown").mime("text/markdown"),
                        Filter::new("Word").glob("*.docx"),
                        Filter::new("OpenDocument Text").glob("*.odt"),
                        Filter::new("Rich Text").glob("*.rtf").mime("text/rtf"),
                    ],
                    0,
                ),
            ),
            Purpose::Picture => (
                "Insert Picture",
                FilePanel::open(dir).filters(
                    vec![
                        Filter::new("Pictures")
                            .glob("*.png")
                            .glob("*.jpg")
                            .glob("*.jpeg")
                            .glob("*.gif")
                            .glob("*.webp")
                            .glob("*.bmp")
                            .glob("*.tif")
                            .glob("*.tiff")
                            .glob("*.heic")
                            .glob("*.avif")
                            .glob("*.jxl")
                            .mime("image/"),
                    ],
                    0,
                ),
            ),
            Purpose::Export(f) => {
                // The document's name, in the format's extension.
                let stem = Path::new(&title).file_stem().map_or(title.clone(), |s| s.to_string_lossy().into_owned());
                ("Export", FilePanel::save(dir, format!("{stem}.{}", f.extension())))
            }
        };
        let (id, answer, answered) = self.panel_answer(cx);
        let window = file_panel::show(name, panel, move |chose| {
            answered(Asked::File(
                purpose,
                match chose.result {
                    PanelResult::Chosen(path) => Some(path),
                    _ => None,
                },
            ));
        });
        self.panels.push(Panel { id, window: PanelWindow::File(window), answer });
    }

    /// What the Print panel chose (None: cancelled).
    fn print_chosen(&mut self, choice: Option<olo_print::panel::Choice>, cx: &mut Cx<Self>) {
        let Some(choice) = choice else { return };
        match choice.printer.clone() {
            // A PDF: where to, first.
            None => {
                self.pdf_setup = Some((choice.paper, choice.pages));
                self.ask_panel(Purpose::Export(Format::Pdf), cx);
            }
            Some(printer) => self.print(printer, choice, cx),
        }
    }

    /// What a file panel of this document's chose (None: cancelled).
    fn chosen(&mut self, purpose: Purpose, path: Option<PathBuf>, cx: &mut Cx<Self>) {
        // (Cancelling a Save As drops what was to follow it: that came
        // with the panel.)
        let Some(path) = path else { return };
        match purpose {
            Purpose::Open => to_hub(ToHub::Open(path)),
            Purpose::SaveAs(after) => self.save(Some(path), after, cx),
            Purpose::Picture => self.put_picture(path, cx),
            Purpose::Import => to_hub(ToHub::Import(path)),
            Purpose::Export(f) => self.export(path, f, cx),
        }
    }

    /// What a worker needs to set the document on pages (as its window
    /// draws it).
    fn page_input(&self) -> (pages::Input, String) {
        let d = self;
        let input = pages::Input {
            text: d.doc.text().to_owned(),
            runs: d.doc.runs().to_vec(),
            paras: d.doc.paras().to_vec(),
            align: d.doc.align,
            page: d.doc.page.clone(),
            text_system: olo_kit::text_system(),
            source: d.source(),
        };
        (input, d.title())
    }

    /// Print the document on `printer` (set, made a PDF and sent on a
    /// worker).
    fn print(&mut self, printer: String, choice: olo_print::panel::Choice, cx: &mut Cx<Self>) {
        let (input, title) = self.page_input();
        let to = cx.messenger();
        std::thread::spawn(move || {
            let pages = chosen(pages::pages(input, choice.paper), choice.pages);
            let r = olo_print::pdf(&pages, &title).and_then(|pdf| {
                let job = olo_print::ipp::Job { name: title.clone(), copies: choice.copies, media: Some(choice.paper.pwg.into()), pages: None, two_sided: false };
                olo_print::ipp::print(&printer, &pdf, &job)
            });
            to.send(DocMsg::Printed(title, r.map(|_| ())));
        });
    }

    /// Whether a copy in another format can be made now. While its file
    /// is read the window holds an empty document (or the one before a
    /// Revert), and an export made then wrote that to the name chosen:
    /// over the document's own file, when that was the name. A window
    /// waiting to be closed after a failed read holds nothing, or the
    /// text from before that read: neither is the file.
    fn can_export(&self) -> bool {
        !matches!(self.work, Work::Reading(_) | Work::Closing)
    }

    /// A copy of the document in `format` at `to` (on a worker); the
    /// document stays as it is, and where.
    fn export(&mut self, to: PathBuf, format: Format, cx: &mut Cx<Self>) {
        // (Taken before a refusal, so the paper and pages of a PDF that
        // wasn't made don't go to the next one.)
        let setup = if format == Format::Pdf { self.pdf_setup.take() } else { None };
        // The Export commands are greyed then (`may_run`). This is a name
        // chosen in an Export panel that was already open.
        if !self.can_export() {
            let said = if matches!(self.work, Work::Closing) { not_exported_unread_said } else { not_exported_said };
            return app_error(said(&file_name(&to)));
        }
        let done = cx.messenger();
        if format == Format::Pdf {
            let (paper, range) = setup.unwrap_or((olo_print::local_paper(), None));
            let (input, title) = self.page_input();
            std::thread::spawn(move || {
                let pages = chosen(pages::pages(input, paper), range);
                let r = olo_print::pdf(&pages, &title).and_then(|pdf| std::fs::write(&to, pdf).map_err(|e| e.to_string()));
                done.send(DocMsg::Exported(to, r));
            });
            return;
        }
        let d = &*self;
        let (mut text, mut runs, mut paras, mut align, title) = (d.doc.text().to_owned(), d.doc.runs().to_vec(), d.doc.paras().to_vec(), d.doc.align, d.title());
        let page = d.doc.page.clone();
        let source = d.source();
        std::thread::spawn(move || {
            // Markdown as Markdown is its own text, as written.
            let own = matches!(source, Some(convert::Source::Markdown(_))) && format == Format::Markdown;
            if let Some(source) = source.as_ref().filter(|_| !own) {
                (text, runs, paras) = convert::styled_copy(&text, source);
                align = Align::Left;
            }
            let rich = || convert::with_page(convert::to_rich(&text, &runs, &paras, align), page.as_ref());
            let out = match format {
                Format::Markdown if own => Ok(text.clone().into_bytes()),
                Format::Markdown => Ok(convert::to_markdown(&text, &runs, &paras).into_bytes()),
                Format::Html => Ok(convert::to_html(&text, &runs, &paras, &title, align).into_bytes()),
                Format::Word => olo_richtext::write_docx(&rich()),
                Format::OpenDocument => olo_richtext::write_odt(&rich()),
                Format::Rtf => olo_richtext::write_rtf(&rich()),
                Format::Pdf => unreachable!("made above"),
            };
            let r = out.and_then(|bytes| std::fs::write(&to, bytes).map_err(|e| e.to_string()));
            done.send(DocMsg::Exported(to, r));
        });
    }

    /// The Find or Replace window for this document (one each).
    fn open_find(&mut self, replace: bool, cx: &mut Cx<Self>) {
        let k = usize::from(replace);
        if let Some(w) = &self.finds[k]
            && w.is_open(cx)
        {
            w.with(cx, |cx| cx.activate_window());
            return;
        }
        let (title, h) = if replace { ("Replace", REPLACE_H) } else { ("Find", FIND_H) };
        let (doc, shared) = (cx.view_ref(), self.shared.clone());
        self.finds[k] = olo_kit::open_window_here(cx, WindowOptions::new(title, FIND_W, h).min_size(FIND_W, h).child(), move |cx| FindView::new(shared, doc, replace, cx));
    }

    /// Document ▸ Header & Footer… (one window).
    fn open_margins(&mut self, cx: &mut Cx<Self>) {
        if let Some(w) = &self.margins
            && w.is_open(cx)
        {
            w.with(cx, |cx| cx.activate_window());
            return;
        }
        // Pages numbered at the foot until it's set otherwise.
        let page = self.doc.page.clone().unwrap_or_else(|| doc::Page { footer: [String::new(), "{page}".into(), String::new()], ..doc::Page::default() });
        let doc = cx.view_ref();
        self.margins = olo_kit::open_window_here(cx, WindowOptions::new("Header & Footer", MARGINS_W, MARGINS_H).dialog(), move |cx| MarginsView::new(doc, &page, cx));
    }

    /// Put the picture at `path` in the document (at its selection), its
    /// size read on a worker.
    fn put_picture(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        let to = cx.messenger();
        std::thread::spawn(move || {
            let px = pictures::pixels(&path);
            to.send(DocMsg::Picture(path, px, None, None));
        });
        cx.activate_window();
    }

    /// Find the search text from the selection; false if it isn't there.
    fn find_next(&mut self, cx: &mut Cx<Self>) -> bool {
        self.find_step(false, cx)
    }

    /// [`find_next`](Self::find_next), or (`back`) the match the other
    /// way: Find Previous.
    fn find_step(&mut self, back: bool, cx: &mut Cx<Self>) -> bool {
        let s = self.shared.common().search.clone();
        self.find_with(&s, back, cx)
    }

    /// [`find_step`](Self::find_step) as `s` says (a Find window's own
    /// search, as it was asked: not whatever the windows share by the
    /// time this document gets to it).
    fn find_with(&mut self, s: &Search, back: bool, cx: &mut Cx<Self>) -> bool {
        let mut s = s.clone();
        s.backwards ^= back;
        let sel = self.bytes();
        let from = if s.backwards { sel.start } else { sel.end };
        let found = doc::find(self.doc.text(), &s.find, from, s.backwards, s.case, s.wrap);
        if let Some(r) = &found {
            self.select_bytes(r.clone());
            cx.invalidate();
        }
        found.is_some()
    }

    /// Replace the match (the selection, if it is one, else the next) or
    /// every one, as the windows' search says, selecting what went in;
    /// false if there was none.
    fn replace(&mut self, cx: &mut Cx<Self>) -> bool {
        let s = self.shared.common().search.clone();
        self.replace_with(&s, cx)
    }

    /// [`replace`](Self::replace) as `s` says (a Replace window's own
    /// search, as it was asked: two documents' Replace windows asked at
    /// once each replaced with what the other had set: review,
    /// 2026-11-28).
    fn replace_with(&mut self, s: &Search, cx: &mut Cx<Self>) -> bool {
        let selection = self.bytes();
        let fixed = !self.editable();
        let Some((change, select)) = replace_in(&mut self.doc, s, selection, fixed) else { return false };
        self.changed(change, select);
        cx.invalidate();
        true
    }

    /// Whether the document can be changed: it has been read, and its
    /// file is one the window may write.
    fn editable(&self) -> bool {
        !self.read_only && !self.loading()
    }

    /// The file is being read.
    fn loading(&self) -> bool {
        matches!(self.work, Work::Reading(_))
    }

    /// The document is being written.
    fn saving(&self) -> bool {
        matches!(self.work, Work::Writing { .. })
    }

    /// Gives the writer that is out what is to follow it, and says
    /// whether one is out. Closing always follows. Reverting follows
    /// only a writer of the document's own file with nothing following
    /// yet: a writer making another file (Save As) ends what the
    /// document had to revert to. Nothing never replaces what follows.
    fn writer_takes(&mut self, after: After) -> bool {
        let Work::Writing { to, after: follows, .. } = &mut self.work else { return false };
        match after {
            After::Nothing => {}
            After::Close => *follows = After::Close,
            After::Revert => {
                if *follows == After::Nothing && self.path.as_ref() == Some(to) {
                    *follows = After::Revert;
                }
            }
        }
        true
    }

    /// The misspelled word last right-clicked, while it is still the
    /// text at its place.
    fn misspelled(&self) -> Option<&Misspelled> {
        self.spell.as_ref().filter(|m| self.doc.text().get(m.at.clone()) == Some(m.word.as_str()))
    }

    /// Whether `command` may run now. `run` asks before it does
    /// anything, so a menu, a tool bar and an agent's command all pass
    /// here, and the menus grey what this refuses (`as_runs`): what a
    /// person finds greyed, no other caller can do.
    fn may_run(&self, command: &str) -> bool {
        use olo_kit::app_menu;
        match command {
            // Save and Save As write the document as it stands: one
            // that has been read, with no save under way.
            "save" | "save-as" => self.work == Work::Idle,
            // The spelling menu's commands are about the word last
            // right-clicked, while it is still the text at its place.
            c if c.starts_with("spell:") => self.editable() && self.misspelled().is_some(),
            // A copy in another format is made from a document that has
            // been read.
            c if c.starts_with("export:") => self.can_export(),
            c if ANY_DOCUMENT.contains(&c) => true,
            // (The kit's own, which it runs itself: About, Preferences,
            // Keyboard Shortcuts.)
            app_menu::ABOUT | app_menu::SHORTCUTS | app_menu::SETTINGS => true,
            c if app_menu::settings_target(c).is_some() => true,
            // Every other command needs a document that can be changed,
            // whatever its name carries (a size, a colour, a table's
            // row).
            _ => self.editable(),
        }
    }

    /// A command from the menus, the tool bars or the text's right-click
    /// menu.
    fn run(&mut self, command: &str, cx: &mut Cx<Self>) {
        if !self.may_run(command) {
            return;
        }
        match command {
            "new" => to_hub(ToHub::New),
            "new-rich" => to_hub(ToHub::NewRich),
            "open" => self.ask_panel(Purpose::Open, cx),
            "import" => self.ask_panel(Purpose::Import, cx),
            "export:pdf" => self.ask_panel(Purpose::Export(Format::Pdf), cx),
            "export:md" => self.ask_panel(Purpose::Export(Format::Markdown), cx),
            "export:html" => self.ask_panel(Purpose::Export(Format::Html), cx),
            "export:docx" => self.ask_panel(Purpose::Export(Format::Word), cx),
            "export:odt" => self.ask_panel(Purpose::Export(Format::OpenDocument), cx),
            "export:rtf" => self.ask_panel(Purpose::Export(Format::Rtf), cx),
            "insert-picture" => self.ask_panel(Purpose::Picture, cx),
            "print" => {
                let (id, answer, answered) = self.panel_answer(cx);
                let window = olo_print::panel::kit::show(olo_print::panel::kit::window_options("Print"), None, move |choice| answered(Asked::Print(choice)));
                self.panels.push(Panel { id, window: PanelWindow::Print(window), answer });
            }
            "margins" => self.open_margins(cx),
            "save" => self.save(None, After::Nothing, cx),
            "save-as" => self.ask_panel(Purpose::SaveAs(After::Nothing), cx),
            "close" => self.leave(After::Close, cx),
            "quit" => to_hub(ToHub::Quit),
            olo_kit::tracker::COMMAND => {
                if let Some(path) = self.path.clone()
                    && let Err(e) = olo_kit::tracker::open(&path)
                {
                    self.error(olo_kit::tr!("“{}” couldn't be shown in Tracker. {}", file_name(&path), e), cx);
                }
            }
            "revert" => {
                let message = olo_kit::tr!("Revert to the last saved version of “{}”?", self.title());
                let asked = self.path.clone();
                let doc = cx.view_ref();
                let _ = open_alert(cx, "StyledEdit", "warning", &message, &["Cancel", "Revert"], move |choice, cx| {
                    if *choice == Some(1) {
                        let asked = asked.clone();
                        doc.update(cx, move |d, cx| d.revert_confirmed(asked, cx));
                    }
                });
            }
            "find" => self.open_find(false, cx),
            "replace" => self.open_find(true, cx),
            "find-again" => {
                self.find_next(cx);
            }
            // The other way from Find's "Search backwards".
            "find-previous" => {
                self.find_step(true, cx);
            }
            "replace-same" => {
                self.replace(cx);
            }
            "find-selection" => {
                self.shared.common().search.find = self.selected_text().to_owned();
                self.find_next(cx);
            }
            "spelling" => {
                {
                    let mut c = self.shared.common();
                    c.spelling = !c.spelling;
                }
                cx.invalidate();
                to_hub(ToHub::Again(false));
            }
            "spell:learn" | "spell:ignore" => {
                if let (Some(c), Some(Misspelled { word, .. })) = (olo_kit::spell::loaded(), self.misspelled()) {
                    if command == "spell:learn" { c.learn(word) } else { c.ignore(word) }
                }
                self.editor.respell();
                cx.invalidate();
                to_hub(ToHub::Again(true));
            }
            "ruler" => {
                self.edit_command(command, cx);
                self.shared.ruler.store(self.ruler, Ordering::Relaxed);
            }
            "tool-bars" => {
                self.edit_command(command, cx);
                self.shared.tool_bars.store(self.tool_bars, Ordering::Relaxed);
            }
            _ => self.edit_command(command, cx),
        }
    }

    /// Files dropped on the window: a picture goes in the document (at
    /// the caret); anything else opens.
    fn dropped(&mut self, paths: Vec<PathBuf>, cx: &mut Cx<Self>) {
        let editable = self.editable();
        for p in paths {
            if editable && is_picture(&p) {
                self.put_picture(p, cx);
            } else {
                to_hub(ToHub::Open(p));
            }
        }
    }
}

/// Replace as `s` asks in `doc`, `selection` selected: the match (the
/// selection, if it is one, else the next) or every one (`s.all`). The
/// change and what to select after it (what went in; for all, where the
/// selection started), or None where nothing is replaced: no match,
/// nothing to find, or the document can't be changed (`read_only`).
fn replace_in(doc: &mut Doc, s: &Search, selection: Range<usize>, read_only: bool) -> Option<(Change, Range<usize>)> {
    if read_only || s.find.is_empty() {
        return None;
    }
    if s.all {
        let ranges = doc::find_all(doc.text(), &s.find, s.case);
        let change = doc.replace_all(&ranges, &s.replace, selection.clone())?;
        let at = selection.start.min(doc.text().len());
        return Some((change, at..at));
    }
    // The selection itself if it's a match, else the next one.
    let from = if s.backwards { selection.end } else { selection.start };
    let r = doc::find(doc.text(), &s.find, from, s.backwards, s.case, s.wrap)?;
    let change = doc.replace(r.clone(), &s.replace, selection);
    Some((change, r.start..r.start + s.replace.len()))
}

/// The Find or Replace window.
struct FindView {
    shared: Arc<Shared>,
    doc: ViewRef<DocView>,
    replace: bool,
    find: Child<TextField>,
    with: Child<TextField>,
    s: Search,
    /// The last search found nothing: said beside the buttons, until
    /// what's to be found changes.
    not_found: bool,
}

/// What the document says of the search a Find or Replace window asked
/// for: whether it found (or replaced) anything.
struct Searched(bool);

impl FindView {
    fn new(shared: Arc<Shared>, doc: ViewRef<DocView>, replace: bool, cx: &mut Cx<Self>) -> FindView {
        let search = shared.common().search.clone();
        let find = text_field(cx, |f| f.name("Find"));
        let with = text_field(cx, |f| f.name("Replace with"));
        find.update(cx, |f, cx| {
            f.set_text(search.find.clone(), cx);
            f.select_all_text(cx);
        });
        find.focus(cx);
        with.update(cx, |f, cx| f.set_text(search.replace.clone(), cx));
        // (What's to be found changed: no longer "Not found".)
        cx.subscribe(&find, |v: &mut FindView, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Changed | TextFieldEvent::Typed(_)) {
                v.not_found = false;
            }
            cx.invalidate();
        });
        FindView { shared, doc, replace, find, with, s: search, not_found: false }
    }

    /// Cancel (`go` false), or the search: the window goes once the
    /// document has found (or replaced) what's asked; nothing found, it
    /// stays, saying so (`Searched`). It went at once whatever happened,
    /// and a search that found nothing left no sign of it (QA,
    /// 2026-11-28).
    fn done(&mut self, go: bool, cx: &mut Cx<Self>) {
        if !go || self.find.read(cx).text().is_empty() {
            cx.close_window();
            return;
        }
        self.s.find = self.find.read(cx).text().to_owned();
        self.s.replace = self.with.read(cx).text().to_owned();
        // (Kept for the menus' Find Again and the next window; the
        // document searches as this window asked, whatever another
        // window sets meanwhile.)
        self.shared.common().search = self.s.clone();
        let (replace, me, s) = (self.replace, cx.view_ref(), self.s.clone());
        self.doc.update(cx, move |d, cx| {
            let found = if replace { d.replace_with(&s, cx) } else { d.find_with(&s, false, cx) };
            me.send(cx, Searched(found));
        });
    }
}

impl View for FindView {
    type Message = Searched;

    fn message(&mut self, Searched(found): Searched, cx: &mut Cx<Self>) {
        if found {
            // Back to the document, where it's selected.
            self.doc.update(cx, |_, cx| cx.activate_window());
            cx.close_window();
            return;
        }
        self.not_found = true;
        // (Its words chosen, to be typed over.)
        self.find.update(cx, |f, cx| f.select_all_text(cx));
        self.find.focus(cx);
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let divider = if self.replace { 86.0 } else { 40.0 };
        let check = |label: &'static str, on: bool, set: fn(&mut Search, bool)| {
            CheckBox::new(label, on).on_toggle(cx.listener(move |v: &mut FindView, on: &bool, cx| {
                set(&mut v.s, *on);
                // (How it searches changed: what the last search came to
                // no longer says.)
                v.not_found = false;
                cx.invalidate();
            }))
        };
        let label = match (self.replace, self.s.all) {
            (false, _) => "Find",
            (true, false) => "Replace",
            (true, true) => "Replace All",
        };
        let ready = !self.find.read(cx).text().is_empty();
        let mut fields = div().flex().flex_col().gap(px(m::TIGHT)).child(TextControl::new(cx, &self.find).label("Find:").divider(divider));
        if self.replace {
            fields = fields.child(TextControl::new(cx, &self.with).label("Replace with:").divider(divider));
        }
        let mut checks = div().flex().flex_col().child(check("Case-sensitive", self.s.case, |s, on| s.case = on)).child(check("Wrap-around search", self.s.wrap, |s, on| s.wrap = on)).child(check(
            "Search backwards",
            self.s.backwards,
            |s, on| s.backwards = on,
        ));
        if self.replace {
            checks = checks.child(check("Replace all occurrences", self.s.all, |s, on| s.all = on));
        }
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|v: &mut FindView, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    v.done(false, cx);
                    cx.stop_propagation();
                }
            }))
            .child(fields)
            .child(div().h(px(m::SPACING)))
            .child(checks)
            .child(div().flex_1())
            .child(
                button_row()
                    // (The default button's ring at the window's inset, as
                    // the field above ends.)
                    .pr(px(olo_kit::widgets::DEFAULT_RING))
                    .pb(px(olo_kit::widgets::DEFAULT_RING))
                    // What the last search came to, where the row starts
                    // (the buttons keep to the right).
                    .child(div().flex_1().min_w_0().children(self.not_found.then(|| StringView::new(olo_kit::words::tr("Not found")).cut(true).color(style::c(theme::palette().failure)))))
                    .child(Button::new("Cancel").on_click(cx.listener(|v: &mut FindView, _: &ClickEvent, cx| v.done(false, cx))))
                    .child(Button::new(label).default(true).enabled(ready).on_click(cx.listener(|v: &mut FindView, _: &ClickEvent, cx| v.done(true, cx)))),
            )
            .into_any_element()
    }
}

/// Document ▸ Header & Footer…: three parts of each, and where `{page}`
/// and `{pages}` go.
struct MarginsView {
    doc: ViewRef<DocView>,
    fields: [Child<TextField>; 6],
}

impl MarginsView {
    fn new(doc: ViewRef<DocView>, page: &doc::Page, cx: &mut Cx<Self>) -> MarginsView {
        let names = ["Header Left", "Header Center", "Header Right", "Footer Left", "Footer Center", "Footer Right"];
        let texts: Vec<String> = page.header.iter().chain(page.footer.iter()).cloned().collect();
        let fields: [Child<TextField>; 6] = std::array::from_fn(|k| {
            let f = text_field(cx, |f| f.name(names[k]));
            f.update(cx, |f, cx| f.set_text(texts[k].clone(), cx));
            f
        });
        fields[0].focus(cx);
        MarginsView { doc, fields }
    }

    fn done(&mut self, ok: bool, cx: &mut Cx<Self>) {
        let t: Vec<String> = self.fields.iter().map(|f| f.read(cx).text().to_owned()).collect();
        let page = doc::Page { header: [t[0].clone(), t[1].clone(), t[2].clone()], footer: [t[3].clone(), t[4].clone(), t[5].clone()] };
        self.doc.update(cx, move |d, cx| {
            // (A document that can't be changed any more, since this
            // window opened, keeps the header and footer it has.)
            let editable = d.editable();
            if ok && editable && d.doc.page.as_ref() != Some(&page) {
                d.doc.page = Some(page);
                d.doc.generation += 1;
            }
            cx.invalidate();
            cx.activate_window();
        });
        cx.close_window();
    }
}

impl View for MarginsView {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let group = |title: &'static str, fields: &[Child<TextField>]| {
            let mut g = div().flex().flex_col().gap(px(m::TIGHT)).child(heading(title));
            for (f, label) in fields.iter().zip(["Left:", "Center:", "Right:"]) {
                g = g.child(TextControl::new(cx, f).label(label).divider(MARGINS_DIVIDER));
            }
            g
        };
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .on_key_down(cx.listener(|v: &mut MarginsView, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    v.done(false, cx);
                    cx.stop_propagation();
                }
            }))
            .child(group("Header", &self.fields[..3]))
            .child(group("Footer", &self.fields[3..]))
            .child(div().text_size(px(style::SMALL_SIZE)).text_color(style::disabled_text(&p)).child("{page} is each page’s number, {pages} how many there are."))
            .child(div().flex_1())
            .child(
                button_row()
                    .child(Button::new("Cancel").on_click(cx.listener(|v: &mut MarginsView, _: &ClickEvent, cx| v.done(false, cx))))
                    .child(Button::new("OK").default(true).on_click(cx.listener(|v: &mut MarginsView, _: &ClickEvent, cx| v.done(true, cx)))),
            )
            .into_any_element()
    }
}

/// The picture that is the selection (its character alone), if it is one.
fn picture_selected(doc: &Doc, sel: Range<usize>) -> Option<doc::Picture> {
    (doc.text().get(sel.clone())? == editor::PICTURE.to_string()).then(|| doc.style_at(sel.end).picture).flatten()
}

/// A picture file, by its name.
fn is_picture(p: &Path) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "heif" | "avif" | "jxl")
}

/// Titles for alphabetical groups of names, like a dictionary's guide
/// words: each end is cut to the shortest prefix that tells it from the
/// neighbouring group ("Jo – Noto Sans Ar").
fn guide_words(chunks: &[&[String]]) -> Vec<String> {
    fn lcp(a: &str, b: &str) -> usize {
        a.chars().zip(b.chars()).take_while(|(x, y)| x.eq_ignore_ascii_case(y)).count()
    }
    fn cut(name: &str, other: Option<&str>) -> String {
        let n = match other {
            Some(o) => lcp(name, o) + 1,
            // The outer ends just need their first word.
            None => name.split(' ').next().map_or(0, |w| w.chars().count()),
        };
        name.chars().take(n.max(1)).collect::<String>().trim_end().to_owned()
    }
    (0..chunks.len())
        .map(|i| {
            let first = chunks[i].first().map(String::as_str).unwrap_or_default();
            let last = chunks[i].last().map(String::as_str).unwrap_or_default();
            let prev = i.checked_sub(1).and_then(|j| chunks[j].last()).map(String::as_str);
            let next = chunks.get(i + 1).and_then(|c| c.first()).map(String::as_str);
            format!("{} – {}", cut(first, prev), cut(last, next))
        })
        .collect()
}

const STATUS_H: f32 = SCROLL_BAR + 2.0;
const FIND_W: f32 = 340.0;
/// (The default button's ring too, below it: so it is the window's inset
/// from the bottom and the right edge, flush with the field above.)
const FIND_H: f32 = 2.0 * m::WINDOW_INSET + m::CONTROL_HEIGHT + m::SPACING + 3.0 * m::MARK_ROW + m::SPACING + m::CONTROL_HEIGHT + olo_kit::widgets::DEFAULT_RING;
const REPLACE_H: f32 = FIND_H + m::CONTROL_HEIGHT + m::TIGHT + m::MARK_ROW;
/// The Header & Footer window: two headed groups of three fields, a
/// note, and its buttons.
const MARGINS_W: f32 = 420.0;
const MARGINS_H: f32 = 2.0 * m::WINDOW_INSET + 2.0 * (m::MARK_ROW + 3.0 * (m::TIGHT + m::CONTROL_HEIGHT)) + m::SPACING + m::SPACING + m::MARK_ROW + m::SPACING + m::CONTROL_HEIGHT;
const MARGINS_DIVIDER: f32 = 56.0;
/// Between sheets in Page View (points).
const PAGE_GAP: f32 = 16.0;
/// The most room a picture put in takes at first (points): a US Letter
/// page's text across, and most of its height.
const PICTURE_ROOM: (f32, f32) = (468.0, 600.0);

fn main() {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if instance::forward(APP_ID, &args) {
        return;
    }
    olo_kit::run(APP_ID, move |app| {
        instance::listen(APP_ID, olo_kit::proxy());
        let fonts = fonts::Fonts::start(olo_kit::text_system(), |e| to_hub(ToHub::Fonts(e)));
        let shared = Arc::new(Shared {
            common: Mutex::new(Common { search: Search { wrap: true, ..Search::default() }, spelling: true, fonts }),
            ruler: AtomicBool::new(true),
            tool_bars: AtomicBool::new(true),
            saving: Mutex::default(),
        });
        let mut hub = Hub::new(shared.clone());
        // The documents open (unsaved work too), kept for an upgrade:
        // what each window keeps, as one list.
        olo_kit::on_upgrade(|windows| {
            let docs: Vec<serde_json::Value> = windows.iter().filter_map(|s| serde_json::from_str(s).ok()).collect();
            serde_json::to_string(&docs).ok()
        });
        // A save under way: the new version waits.
        let busy = shared.clone();
        olo_kit::upgrade_waits_while(move || busy.saving.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|b| b.upgrade().is_some_and(|b| b.load(Ordering::Relaxed))));
        let restored = olo_kit::restored_state().and_then(|s| serde_json::from_str::<Vec<SavedDoc>>(&s).ok());
        match restored {
            Some(docs) if !docs.is_empty() => {
                hub.restore(docs);
                if hub.docs.is_empty() {
                    hub.new_doc();
                }
            }
            _ => hub.handle_args(&args, None),
        }
        olo_kit::message_handler(app, move |message, _| hub.message(message));
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_ruler_meets_the_editor_frame_at_fractional_scales() {
        use super::{Arc, Common, DocView, Mutex, Shared, WindowOptions, fonts, style};
        use std::time::{Duration, Instant};

        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Untitled", 560.0, 440.0), |cx| {
            let fonts = fonts::Fonts { families: Vec::new(), groups: Vec::new() };
            let shared = Shared { common: Mutex::new(Common { search: Default::default(), spelling: false, fonts }), ruler: true.into(), tool_bars: true.into(), saving: Mutex::default() };
            DocView::new(1, Arc::new(shared), None, 1, cx)
        });
        let mut gaps = Vec::new();
        for scale in [1.25, 1.75] {
            window.with(move |cx| cx.set_headless_scale(scale));
            let until = Instant::now() + Duration::from_secs(10);
            let nodes = loop {
                let (tx, rx) = std::sync::mpsc::channel();
                window.with(move |cx| {
                    let ready = cx.scale_factor() == scale && cx.flush_now();
                    let _ = tx.send(ready.then(|| olo_kit::agent::tree(cx).nodes));
                });
                if let Some(nodes) = rx.recv_timeout(until.saturating_duration_since(Instant::now())).expect("the window takes the scale") {
                    break nodes;
                }
            };
            // The lower indent handles reach the foot of the ruler. The text starts two frame lines inside the scroll view.
            let indent = nodes.iter().find(|n| n.name.as_deref() == Some("Left Indent")).unwrap();
            let text = nodes.iter().find(|n| n.role == "TextInput").unwrap();
            let gap = (text.y * scale).round() - 2.0 * style::line_pixels(scale) - ((indent.y + indent.height) * scale).round();
            if gap != 0.0 {
                gaps.push((scale, gap));
            }
        }
        window.close();
        assert!(gaps.is_empty(), "space below the ruler (scale, device pixels): {gaps:?}");
    }

    use std::{
        path::{Path, PathBuf},
        sync::mpsc,
        time::Duration,
    };

    use super::{
        After, Align, Arc, Asked, ClipboardEntry, ClipboardItem, Common, DocMsg, DocView, EditorHost as _, Format, Hub, Misspelled, Mutex, Ordering, PanelWindow, Purpose, Run, SavedDoc, Shared,
        Stamp, Style, ToHub, Unsaved, WindowOptions, Work, doc, file_panel, fonts, stamp, to_hub,
    };
    use olo_kit::{Cx, View, WindowHandle, words::tr};

    /// Ends a test whose window never answers; no test waits this long.
    const HANG_GUARD: Duration = Duration::from_secs(75);

    fn shared() -> Arc<Shared> {
        let fonts = fonts::Fonts { families: Vec::new(), groups: Vec::new() };
        Arc::new(Shared { common: Mutex::new(Common { search: Default::default(), spelling: false, fonts }), ruler: true.into(), tool_bars: true.into(), saving: Mutex::default() })
    }

    /// A document's window, reading `path` if it is given one, as the
    /// app opens it.
    fn open(path: Option<&Path>) -> WindowHandle<DocView> {
        let path = path.map(Path::to_owned);
        olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| {
            let mut d = DocView::new(1, shared(), path.clone(), 1, cx);
            if let Some(path) = path {
                d.load(path, cx);
            }
            d
        })
    }

    /// Something done in the window, on its looper, after everything
    /// sent to it so far: what it gave.
    fn on<R: Send + 'static>(window: &WindowHandle<DocView>, f: impl FnOnce(&mut DocView, &mut Cx<DocView>) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        window.update(move |d, cx| {
            let _ = tx.send(f(d, cx));
        });
        rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the document's window")
    }

    /// Waits for the window's workers: its file read, its styles looked
    /// at, its save answered. The window says when the last has
    /// (`DocView::tell_rest`).
    fn settled(window: &WindowHandle<DocView>, road: &str) {
        let (tx, rx) = mpsc::channel();
        window.update(move |d, _| {
            d.at_rest.push(tx);
            d.tell_rest();
        });
        rx.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("{road}: hit the hang guard waiting for the document's window to come to rest"));
    }

    /// Holds the next worker the window starts (a read, a save) before
    /// it touches the file, until the test gives its word (`released`).
    fn hold_next(window: &WindowHandle<DocView>) -> mpsc::Sender<()> {
        let (release, held) = mpsc::channel();
        on(window, move |d, _| d.held = Some(held));
        release
    }

    /// Lets a held worker go, and waits for the window to take its
    /// answer. (Asked for before the worker goes: a window that closes
    /// on that answer can't be asked after.)
    fn released(window: &WindowHandle<DocView>, release: mpsc::Sender<()>, road: &str) {
        let (tx, rest) = mpsc::channel();
        on(window, move |d, _| d.at_rest.push(tx));
        let _ = release.send(());
        rest.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("{road}: hit the hang guard waiting for the held worker's answer"));
    }

    /// Runs `f` on an open window, or returns `None` if the window has closed.
    fn answer<R: Send + 'static>(window: &WindowHandle<DocView>, f: impl FnOnce(&mut DocView) -> R + Send + 'static) -> Option<R> {
        let (tx, rx) = mpsc::channel();
        window.update(move |d, _| {
            let _ = tx.send(f(d));
        });
        // A closed window drops what is sent to it, and the sender with it.
        match rx.recv_timeout(HANG_GUARD) {
            Ok(answer) => Some(answer),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("hit the hang guard waiting for the document's window"),
        }
    }

    /// A document's window whose first read of `path` is held before it
    /// touches the file, until the test gives its word (`released`).
    fn open_reading(path: &Path) -> (WindowHandle<DocView>, mpsc::Sender<()>) {
        let (release, held) = mpsc::channel();
        let path = path.to_owned();
        let window = olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| {
            let mut d = DocView::new(1, shared(), Some(path.clone()), 1, cx);
            d.held = Some(held);
            d.load(path, cx);
            d
        });
        (window, release)
    }

    /// Stops a window's looper until the test gives its word on the
    /// sender returned. What is sent to the window meanwhile waits in
    /// its queue, in the order sent.
    fn paused<V: View>(window: &WindowHandle<V>) -> mpsc::Sender<()> {
        let (go, held) = mpsc::channel::<()>();
        let (stopped, there) = mpsc::channel();
        window.with(move |_| {
            let _ = stopped.send(());
            let _ = held.recv_timeout(HANG_GUARD);
        });
        there.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for a window to stop");
        go
    }

    /// Waits until a window has closed and its looper has ended.
    fn ended<V: View>(window: &WindowHandle<V>, road: &str) {
        let (tx, rx) = mpsc::channel();
        window.looper().on_end(move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("{road}: hit the hang guard waiting for the window to close"));
    }

    /// Closes every window the program still has and waits for each to
    /// end. A refusal is said in an alert of the app's, which outlives
    /// the document it is about. Left open, it is read by the next
    /// test's `said`, which asks every window of the program.
    fn close_what_is_left() {
        let loopers = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            let _ = reply.send(cx.looper().handle());
            cx.close_window();
        });
        for looper in loopers {
            let (tx, rx) = mpsc::channel();
            looper.on_end(move || {
                let _ = tx.send(());
            });
            rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for a window left open to close");
        }
    }

    /// Runs the calling test as a program of its own. A program runs
    /// once in a process, and the other tests share the lint's, which
    /// stays with no window open and gives an app's messages nowhere to
    /// go. A test of what StyledEdit does as its last window closes, or
    /// of what the app does with what its windows send it, runs itself
    /// again as a child process. True in the child, where the test goes
    /// on. False in the parent, which has checked that the child passed.
    fn own_program(test: &str) -> bool {
        const CHILD: &str = "OLO_TEST_STYLEDEDIT_OWN_PROGRAM";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", &format!("tests::{test}"), "--nocapture"]).env(CHILD, "1");
        let (ran, out, err) = crate::pictures::tests::finish_child(command, test);
        assert!(ran.success() && out.contains("1 passed"), "{test} failed in its own program:\n{out}\n{err}");
        false
    }

    /// Starts StyledEdit as a program of the test's own: it ends with
    /// its last window, and what its windows and workers send the app
    /// reaches a hub, as in `main`. The receiver hears when the program
    /// has ended.
    fn styled_edit() -> mpsc::Receiver<()> {
        olo_kit::lint::program_that_ends(|app| {
            let mut hub = Hub::new(shared());
            olo_kit::message_handler(app, move |message, _| hub.message(message));
        })
    }

    /// Runs `f` on the app's looper with the hub after everything sent to
    /// the app so far, and returns its result. If the program has already
    /// ended, the test fails here.
    fn hub<R: Send + 'static>(f: impl FnOnce(&mut Hub) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        to_hub(ToHub::Test(Box::new(move |hub| {
            let _ = tx.send(f(hub));
        })));
        rx.recv_timeout(HANG_GUARD).expect("StyledEdit ended with something still to do, or hit the hang guard")
    }

    /// The documents the app has open: the file each shows, and its
    /// window.
    fn documents() -> Vec<(Option<PathBuf>, WindowHandle<DocView>)> {
        hub(|hub| hub.docs.iter().map(|d| (d.path.clone(), d.window.clone())).collect())
    }

    fn files(documents: &[(Option<PathBuf>, WindowHandle<DocView>)]) -> Vec<Option<PathBuf>> {
        documents.iter().map(|(path, _)| path.clone()).collect()
    }

    /// Opens `path` as the app does, and returns its document's window
    /// once the file is read.
    fn opened(path: &Path) -> WindowHandle<DocView> {
        to_hub(ToHub::Open(path.to_owned()));
        let (_, window) = documents().into_iter().find(|(shown, _)| shown.as_deref() == Some(path)).expect("the app opened no document for the file");
        settled(&window, "opened by the app");
        window
    }

    /// Opens the document's Open or Import panel and has `path` chosen in
    /// it as the document closes: the answer waits in the panel's box
    /// when the window goes. Returns once the app has taken what the
    /// closing sent it, and the window and its panel have closed.
    ///
    /// The window's looper is kept a moment after its window has closed,
    /// until the app has taken those messages. It can last that long by
    /// itself, and the app then finds a document whose window has closed
    /// and whose looper still runs. Kept here, that happens every time.
    fn chosen_as_it_closed(window: &WindowHandle<DocView>, purpose: Purpose, path: &Path) {
        let (panel, answer) = on(window, move |d, cx| {
            d.ask_panel(purpose, cx);
            let panel = d.panels.last().expect("the panel it opened");
            match &panel.window {
                PanelWindow::File(window) => (window.clone(), panel.answer.clone()),
                PanelWindow::Print(_) => unreachable!("a file panel was asked for"),
            }
        });
        // (What the panel does with a file chosen in it. The panel then
        // wakes the window. Here the close comes first, so the wake would
        // go with the window, and the test sends none.)
        assert!(answer.put(Asked::File(purpose, Some(path.to_owned()))).is_none(), "the document's box was marked before the document closed");
        let (go, held) = mpsc::channel::<()>();
        let (closed, there) = mpsc::channel();
        window.with(move |cx| {
            cx.close_window();
            // (Put off on the window's looper: it runs once the window
            // has closed, before the looper looks at anything else.)
            cx.looper().defer(move |_| {
                let _ = closed.send(());
                let _ = held.recv_timeout(HANG_GUARD);
            });
        });
        there.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the document to close");
        hub(|_| ());
        let _ = go.send(());
        ended(window, "a document closed with a file chosen in its panel");
        ended(&panel, "the panel of a document that closed");
    }

    /// Holds the next import's worker before it reads the file, until
    /// the test gives its word on the sender. The receiver hears when
    /// the worker's answer is on its way to the app.
    fn hold_import() -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (release, held) = mpsc::channel();
        let (told, answered) = mpsc::channel();
        hub(move |hub| hub.held = Some((held, told)));
        (release, answered)
    }

    /// Lets a held import go and waits until the app has taken its
    /// answer.
    fn imported(release: mpsc::Sender<()>, answered: mpsc::Receiver<()>) {
        let _ = release.send(());
        answered.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the import's worker");
        hub(|_| ());
    }

    /// Presses Save in a Save As panel, and Replace when the name is
    /// that of a file that is there.
    fn choose(panel: &WindowHandle<file_panel::PanelView>) {
        panel.messenger().send(file_panel::PanelMsg::Save);
        panel.messenger().send(file_panel::PanelMsg::Replace(true));
    }

    fn closed(window: &WindowHandle<DocView>) -> bool {
        answer(window, |_| ()).is_none()
    }

    /// Types `more` at the end of the document.
    fn typed(d: &mut DocView, more: &str) {
        let at = d.doc.text().len();
        let change = d.doc.replace(at..at, more, at..at);
        d.changed(change, at + more.len()..at + more.len());
    }

    /// Stands for a read of the window's file that is under way, whose
    /// answer the test holds and gives by hand.
    fn reading(window: &WindowHandle<DocView>) {
        on(window, |d, _| d.work = Work::Reading(d.path.clone().expect("a document with a file")));
    }

    /// Every sentence the program's windows show, as agents read them:
    /// the document's window and any alert over it.
    fn said() -> Vec<String> {
        let trees = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            cx.flush_then(move |cx| {
                let _ = reply.send(olo_kit::agent::tree(cx));
            });
        });
        trees.into_iter().flat_map(|tree| tree.nodes).filter_map(|n| n.name).collect()
    }

    fn says(text: &str) -> bool {
        said().iter().any(|line| line.contains(text))
    }

    /// How many of the sentences the windows show hold `text`.
    fn said_times(text: &str) -> usize {
        said().iter().filter(|line| line.contains(text)).count()
    }

    /// Whether the document can be changed: commands that a person
    /// finds greyed on one that can't be, given by name as an agent
    /// gives them, change it. (Insert Table and Wrap, which have no
    /// check of their own; a size no menu holds, with everything
    /// selected; and Clear.)
    fn can_be_changed(window: &WindowHandle<DocView>) -> bool {
        on(window, |d, cx| {
            let before = (d.doc.text().to_owned(), d.doc.generation);
            for command in ["table:insert", "wrap", "select-all", "size:13.125", "clear"] {
                d.command(command, cx);
            }
            before != (d.doc.text().to_owned(), d.doc.generation)
        })
    }

    /// A styled document, “Agenda” in bold, in a file of its own.
    fn styled(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let bold = vec![Run { len: 6, style: Style { bold: true, ..Style::default() } }];
        doc::save(&path, "Agenda", &bold, &[], Align::Left, true, None).unwrap();
        path
    }

    /// A styled document in a file of its own, its stored styles then
    /// damaged as a torn write leaves them.
    fn damaged(dir: &Path, name: &str) -> PathBuf {
        let path = styled(dir, name);
        doc::testing::damage_styles(&path);
        path
    }

    /// The text `path` holds.
    fn text_in(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// What a window restores from: one document over `path`, with
    /// nothing unsaved or (`unsaved`) with unsaved changes (“Agenda”,
    /// plain), as a build from before this one wrote it, or as this one
    /// does when it knew the styles of the file to be unreadable.
    fn saved_window(path: &Path, unsaved: bool, known_unreadable: bool) -> serde_json::Value {
        let mut state = serde_json::json!({ "path": path, "untitled": 1, "edited": null, "align": "Left", "wrap": true, "selection": [0, 0] });
        if unsaved {
            state["edited"] = serde_json::json!(["Agenda", [{ "len": 6, "style": Style::default() }]]);
        }
        if known_unreadable {
            state["styles_unreadable"] = true.into();
        }
        state
    }

    fn unsaved_over(path: &Path, known_unreadable: bool) -> serde_json::Value {
        saved_window(path, true, known_unreadable)
    }

    /// Makes `path` a folder that can, or can't, be searched.
    fn searchable(path: &Path, yes: bool) {
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(if yes { 0o700 } else { 0o000 })).unwrap();
    }

    /// The windows a restore opens for `state`.
    fn restored(state: serde_json::Value) -> Hub {
        let mut hub = Hub::new(shared());
        hub.restore(serde_json::from_value::<Vec<SavedDoc>>(state).unwrap());
        hub
    }

    /// The status line of a file that can't be written, and of one whose
    /// styles couldn't be read besides, in the language the test runs in.
    fn read_only_said() -> String {
        format!("   {}", tr("Read-only"))
    }

    fn unreadable_said() -> String {
        format!("{}   {}", read_only_said(), tr("Styles unreadable"))
    }

    /// The first line of the alert about `name`'s styles.
    fn alert_about(name: &str) -> String {
        olo_kit::tr!("The styles of “{}” couldn’t be read.", name)
    }

    /// What the window shows of a file whose styles it couldn't read,
    /// and that its text is as it was.
    fn assert_kept_as_read(window: &WindowHandle<DocView>, road: &str) {
        assert!(!can_be_changed(window), "{road}: the document could be changed over styles that weren’t read");
        assert_eq!(on(window, |d, _| d.doc.text().to_owned()), "Agenda", "{road}");
        assert!(says(&unreadable_said()), "{road}: the status line doesn’t say so: {:?}", said());
    }

    /// A save the disk can't keep the styles of wrote nothing, so the
    /// document is as unsaved as it was (answered as saved, closing the
    /// window would lose the work), and the window says what happened
    /// and what to do: not the system's words for the refusal.
    #[test]
    fn a_save_whose_styles_the_disk_cant_keep_leaves_the_document_unsaved_and_says_what_to_do() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Minutes.txt");
        let window = open(None);
        // Typed in, and its save under way, to close the window after.
        let to = path.clone();
        let generation = on(&window, move |d, _| {
            typed(d, "Agenda");
            d.work = Work::Writing { to, generation: d.doc.generation, after: After::Close };
            d.doc.generation
        });
        // What the save's worker answers where the disk refuses the styles.
        window.messenger().send(DocMsg::Saved(generation, path, Err(doc::testing::style_error())));
        assert!(on(&window, |d, _| d.doc.edited() && !d.saving()), "the document isn’t unsaved and at rest");
        assert!(window.is_open(), "the window closed over a save that wrote nothing");
        for paragraph in super::styles_not_kept_said("Minutes.txt").split("\n\n") {
            assert!(says(paragraph), "the alert doesn’t say “{paragraph}”: {:?}", said());
        }
        window.close();
    }

    /// On a disk that keeps no attributes (FAT32, exFAT, NFSv3), a Save
    /// writes the text and says once in the window that the header and
    /// footer weren't kept, which stay in the window. Before, the save
    /// failed and kept nothing; said at every Save, the alert would nag.
    /// A save as the window closes or reverts stops there, the window
    /// open with them in it and the alert its own, and the next Close
    /// closes: closed at once, they went with no alert to read; reverted,
    /// they were read away from a file that hasn't them.
    #[test]
    fn a_disk_without_attributes_saves_the_text_and_says_once_the_header_and_footer_werent_kept() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        doc::testing::refuse_attributes_in(scratch.path());
        let said_about = super::page_not_kept_said("Minutes.md");
        let title = said_about.split("\n\n").next().unwrap().to_owned();
        let opened = |name: &str| {
            let path = scratch.path().join(name);
            std::fs::write(&path, "Agenda").unwrap();
            let window = open(Some(&path));
            settled(&window, "opened");
            (path, window)
        };
        let headed = |window: &WindowHandle<DocView>, more: &'static str| {
            on(window, move |d, _| {
                typed(d, more);
                d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
                d.doc.wrap = false;
            })
        };
        // As a person answers Save to the question a Close or Revert asks.
        let saved_before = |window: &WindowHandle<DocView>, after: After| {
            let release = hold_next(window);
            on(window, move |d, cx| {
                let asked = d.path.clone();
                d.unsaved_answered(asked, after, Some(Unsaved::Save), cx);
            });
            released(window, release, "answered Save");
        };
        let kept_in_window = |window: &WindowHandle<DocView>| answer(window, |d| !d.doc.edited() && d.doc.page.is_some());

        let (path, window) = opened("Minutes.md");
        headed(&window, " for Monday");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        settled(&window, "saved");
        assert_eq!(kept_in_window(&window), Some(true), "unsaved, or the header and footer left the window");
        headed(&window, " and Tuesday");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        settled(&window, "saved again");
        assert_eq!(said_times(&title), 1, "{:?}", said());
        headed(&window, " and Friday");
        saved_before(&window, After::Close);
        assert_eq!(text_in(&path), "Agenda for Monday and Tuesday and Friday");
        assert!(closed(&window), "said once already, a save as the window closed didn’t close it");

        // Said first by a save as it closes: the window stays.
        let (path, window) = opened("Notes.md");
        headed(&window, " for Monday");
        saved_before(&window, After::Close);
        assert_eq!(text_in(&path), "Agenda for Monday");
        assert_eq!(kept_in_window(&window), Some(true), "the window closed over the alert, or the header and footer left it");
        for paragraph in super::page_not_kept_said("Notes.md").split("\n\n") {
            assert!(says(paragraph), "the alert doesn’t say “{paragraph}”: {:?}", said());
        }
        on(&window, |d, cx| d.command("close", cx));
        assert!(closed(&window), "the next Close didn’t close");

        // And as it reverts: the text is saved, and nothing is read away.
        let (path, window) = opened("Plans.md");
        headed(&window, " for Monday");
        saved_before(&window, After::Revert);
        assert_eq!(text_in(&path), "Agenda for Monday");
        assert_eq!(kept_in_window(&window), Some(true), "reverted over the alert, or the header and footer left the window");
        // Restored after an upgrade: clean, with them, and not said again
        // at its next save.
        let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        window.close();
        let hub = restored(serde_json::json!([state]));
        let back = &hub.docs[0].window;
        settled(back, "restored");
        assert_eq!(kept_in_window(back), Some(true), "restored without the header and footer it showed, or unsaved");
        headed(back, " and Tuesday");
        on(back, |d, cx| d.save(None, After::Nothing, cx));
        settled(back, "saved after the restore");
        assert_eq!(text_in(&path), "Agenda for Monday and Tuesday");
        assert_eq!(said_times(&title), 0, "said again after the restore: {:?}", said());
        back.close();
    }

    /// A document in a folder whose name isn't UTF-8 keeps its unsaved
    /// work through an upgrade. Before, its window's snapshot couldn't be
    /// written, and the upgrade lost the document with its changes.
    #[test]
    fn a_document_in_a_folder_named_beyond_utf8_survives_an_upgrade() {
        use std::os::unix::ffi::OsStrExt as _;
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let folder = scratch.path().join(std::ffi::OsStr::from_bytes(b"Caf\xe9"));
        std::fs::create_dir(&folder).unwrap();
        let notes = folder.join("Notes.md");
        std::fs::write(&notes, "Agenda").unwrap();
        let window = open(Some(&notes));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, " for Monday"));
        let state = on(&window, |d, cx| d.save_state(cx)).expect("no snapshot: the upgrade would lose the document");
        window.close();
        let hub = restored(serde_json::json!([serde_json::from_str::<serde_json::Value>(&state).unwrap()]));
        let back = &hub.docs[0].window;
        settled(back, "restored");
        let shown = on(back, |d, _| (d.doc.text().to_owned(), d.doc.edited(), d.path.clone()));
        assert_eq!(shown, ("Agenda for Monday".to_owned(), true, Some(notes)));
        back.close();
    }

    /// The printer picture the tests put in documents.
    const PRINTER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png");

    /// A document of a bold line, a table row with a picture in its first
    /// cell, and a picture of its own, its header "Minutes": the
    /// pictures' files `in_cell` and `below`.
    fn with_pictures(in_cell: &str, below: &str) -> doc::Doc {
        let picture = |path: &str, alt: &str| Style { picture: Some(doc::Picture { path: path.into(), width: 48.0, height: 48.0, alt: alt.into() }), ..Style::default() };
        let runs = vec![
            Run { len: 6, style: Style { bold: true, ..Style::default() } },
            Run { len: 5, style: Style::default() },
            Run { len: 3, style: picture(in_cell, "A logo") },
            Run { len: 5, style: Style::default() },
            Run { len: 3, style: picture(below, "A printer") },
        ];
        let row = doc::Para { row: Some(doc::Row { columns: vec![0.5, 0.5], header: false }), ..doc::Para::default() };
        let mut doc = doc::Doc::with_paras("Agenda\nLogo\u{FFFC}\tSam\n\u{FFFC}".into(), Some(runs), Some(vec![doc::Para::default(), row, doc::Para::default()]));
        doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
        doc.saved_generation = 0;
        doc
    }

    /// The descriptions of a Rich Text document's pictures, in order,
    /// those in a table's cells too.
    fn pictures_in(doc: &olo_richtext::Document) -> Vec<String> {
        let paragraphs = doc.paragraphs.iter().flat_map(|p| std::iter::once(p).chain(p.table.iter().flat_map(|t| t.rows.iter().flatten().flatten())));
        paragraphs.filter_map(|p| p.picture.as_ref()).map(|p| p.alt.clone()).collect()
    }

    /// A styled document saved under a .rtf name (in any case) is a Rich
    /// Text file, written over the one there: its header, styles and
    /// pictures (one in a table's cell, each with its description) are
    /// inside it, and no styles in attributes beside it. Read again by
    /// the window (opened again, changed by another program, reverted),
    /// it is that document. Written as before, it was plain text with
    /// the styles beside it, which no other program reads as Rich Text,
    /// and the picture in the cell was left out; read again as before,
    /// the window showed the file's RTF as its text.
    #[test]
    fn a_document_saved_under_a_rich_text_name_is_rich_text() {
        // (Read again, its pictures are kept in the cache: this runs in a
        // cache of its own.)
        if let Some(dir) = crate::pictures::tests::own_cache("tests::a_document_saved_under_a_rich_text_name_is_rich_text") {
            assert_eq!(crate::pictures::tests::held_in(&dir), 1, "the picture read back, kept in its own cache");
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.RTF");
        std::fs::write(&path, "An older report").unwrap();
        let window = open(None);
        let to = path.clone();
        on(&window, move |d, cx| {
            d.reset(with_pictures(PRINTER, PRINTER), 0..0);
            d.save(Some(to), After::Nothing, cx);
        });
        settled(&window, "saved as Rich Text");
        let read = olo_richtext::read(&path).expect("a Rich Text file");
        assert_eq!(read.header[1], "Minutes");
        assert!(read.paragraphs.iter().flat_map(|p| &p.spans).any(|s| s.text == "Agenda" && s.bold), "{read:?}");
        assert_eq!(pictures_in(&read), ["A logo", "A printer"]);
        // (The same file under a plain text name: no styles beside it.)
        let plain = scratch.path().join("Report.txt");
        std::fs::hard_link(&path, &plain).unwrap();
        assert!(doc::load(&plain).unwrap().runs.is_none(), "styles were kept in attributes beside a Rich Text file");
        std::fs::remove_file(&plain).unwrap();
        assert!(on(&window, |d, _| !d.doc.edited() && d.rich), "saved as Rich Text, the window isn’t a saved Rich Text document");

        // What the window shows: its text, its pictures, its header,
        // whether it is unsaved, and how it shows.
        let shown = |window: &WindowHandle<DocView>| {
            on(window, |d, _| {
                let pictures: Vec<String> = d.doc.runs().iter().filter_map(|r| r.style.picture.as_ref()).map(|p| p.alt.clone()).collect();
                (d.doc.text().to_owned(), pictures, d.doc.page.as_ref().map(|p| p.header[1].clone()), d.doc.edited(), d.mode.id())
            })
        };
        let s = String::from;
        let as_saved = (s("Agenda\nLogo\u{FFFC}\tSam\n\u{FFFC}"), vec![s("A logo"), s("A printer")], Some(s("Minutes")), false, s("styled"));
        // Opened again, as an upgrade does.
        let file = path.clone();
        on(&window, move |d, cx| d.load(file, cx));
        settled(&window, "opened again");
        assert_eq!(shown(&window), as_saved, "opened again");
        // Changed by another program.
        let monday = olo_richtext::Document {
            paragraphs: vec![olo_richtext::Paragraph { spans: vec![olo_richtext::Span::default().with_text("Minutes of Monday")], ..Default::default() }],
            ..Default::default()
        };
        std::fs::write(&path, olo_richtext::write_rtf(&monday).unwrap()).unwrap();
        window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
        settled(&window, "changed by another program");
        let monday = (s("Minutes of Monday"), Vec::new(), None, false, s("styled"));
        assert_eq!(shown(&window), monday, "changed by another program");
        // Reverted.
        on(&window, |d, cx| {
            typed(d, " and Tuesday");
            let asked = d.path.clone();
            d.revert_confirmed(asked, cx);
        });
        settled(&window, "reverted");
        assert_eq!(shown(&window), monday, "reverted");
        window.close();
    }

    /// Plain text whose first line looks like markup or a script (`<?xml`,
    /// `#!/bin/sh`), saved under a .rtf name, stays Rich Text: saved again,
    /// the file is Rich Text still, and Document ▸ Language offers no other
    /// language while the name is .rtf, from the start of its first save
    /// (asked by name, as an agent does, it is refused as the menu greys
    /// it). Before, the first save made the window XML, and a switch while
    /// the first save was written was let through; either way the next
    /// save wrote its text as it was over the Rich Text file.
    #[test]
    fn plain_text_saved_under_a_rich_text_name_stays_rich_text() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.rtf");
        let window = open(None);
        let to = path.clone();
        on(&window, move |d, cx| {
            typed(d, "<?xml version=\"1.0\"?>");
            d.save(Some(to), After::Nothing, cx);
        });
        settled(&window, "saved as Rich Text");
        on(&window, |d, cx| {
            typed(d, "\n<report/>");
            d.choose_language("markdown");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved again");
        let lines = |path: &Path| {
            let read = olo_richtext::read(path).expect("still a Rich Text file");
            read.paragraphs.iter().map(|p| p.spans.iter().map(|s| s.text.as_str()).collect()).collect::<Vec<String>>()
        };
        assert_eq!(lines(&path), ["<?xml version=\"1.0\"?>", "<report/>"]);
        // How it shows, and the languages Document ▸ Language offers.
        let offered = |d: &DocView| {
            let items = super::language_menu(d).items;
            let enabled = items.iter().filter_map(|i| match i {
                olo_kit::menu::MenuItem::Action(a) if a.enabled => Some(a.command.to_string()),
                _ => None,
            });
            (d.mode.id(), enabled.collect::<Vec<_>>())
        };
        let rich_text_only = ("styled".to_owned(), vec!["language:styled".to_owned()]);
        assert_eq!(on(&window, move |d, _| offered(d)), rich_text_only);
        window.close();
        // The same while its first save under a .rtf name is written:
        // Markdown asked for by an agent is refused, and the menu offers
        // no other.
        let notes = scratch.path().join("Notes.rtf");
        let window = open(None);
        let release = hold_next(&window);
        let to = notes.clone();
        on(&window, move |d, cx| {
            typed(d, "# Agenda");
            d.save(Some(to), After::Nothing, cx);
        });
        let while_written = on(&window, move |d, cx| {
            d.command("language:markdown", cx);
            offered(d)
        });
        assert_eq!(while_written, rich_text_only, "another language while the first save was written");
        released(&window, release, "saved as Rich Text");
        on(&window, |d, cx| {
            typed(d, "\nfor Monday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved again");
        assert_eq!(lines(&notes), ["# Agenda", "for Monday"]);
        window.close();
    }

    /// A save as Rich Text with a picture that can't be read whole (gone,
    /// in a table's cell too, cut short, or a pipe in its place) writes
    /// nothing over the file there, leaves the document unsaved and says
    /// which picture, or how many, and what to do. Before, the picture in a
    /// cell was left out with nothing said, one cut short was written as it
    /// was, and a pipe held up the save, and Close and Quit, for ever.
    #[test]
    fn a_picture_that_cant_be_read_stops_a_save_as_rich_text() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.rtf");
        std::fs::write(&path, "An older report").unwrap();
        let printer = std::fs::read(PRINTER).unwrap();
        let named = |name: &str, bytes: &[u8]| {
            let file = scratch.path().join(name);
            if !bytes.is_empty() {
                std::fs::write(&file, bytes).unwrap();
            }
            file.to_string_lossy().into_owned()
        };
        let gone = named("gone.png", &[]);
        let cut = named("cut.png", &printer[..4]);
        // (Every row there, its last chunk, IEND, not.)
        let unended = named("unended.png", &printer[..printer.len() - 12]);
        // (A photo cut off in its scan, with no end of image.)
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| image::Rgb([(x * 4) as u8, (y * 4) as u8, 128]))).write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let jpeg = jpeg.into_inner();
        let cut_photo = named("cut.jpg", &jpeg[..jpeg.len() * 2 / 3]);
        // (A pipe in its place, which nothing writes: read as a file, the
        // save would wait for ever, and Close and Quit with it.)
        let pipe = scratch.path().join("pipe.png");
        let fifo = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(pipe.as_os_str())).unwrap();
        // SAFETY: a valid C string, alive for the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "a pipe made");
        let pipe = pipe.to_string_lossy().into_owned();
        let one = |name: &str| olo_kit::tr!("The picture “{}” can’t be read. Put its file back or remove it from the document, then save again.", name);
        let cases = [
            (gone.clone(), PRINTER.to_owned(), one("gone.png")),
            (PRINTER.to_owned(), cut.clone(), one("cut.png")),
            (PRINTER.to_owned(), unended, one("unended.png")),
            (PRINTER.to_owned(), cut_photo, one("cut.jpg")),
            (PRINTER.to_owned(), pipe, one("pipe.png")),
            (
                gone,
                cut,
                olo_kit::words::count(
                    2,
                    "1 picture in this document can’t be read. Put its file back or remove it from the document, then save again.",
                    "{n} pictures in this document can’t be read. Put their files back or remove them from the document, then save again.",
                ),
            ),
        ];
        for (in_cell, below, reason) in cases {
            let window = open(None);
            let to = path.clone();
            on(&window, move |d, cx| {
                d.reset(with_pictures(&in_cell, &below), 0..0);
                d.save(Some(to), After::Nothing, cx);
            });
            settled(&window, "refused");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "An older report", "the file there was written over ({reason})");
            assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 5, "something was written beside it ({reason})");
            assert!(on(&window, |d, _| d.doc.edited() && d.path.is_none()), "the document isn’t unsaved and untitled ({reason})");
            assert!(says(&olo_kit::tr!("“{}” couldn't be saved. {}", "Report.rtf", reason)), "{:?}", said());
            window.close();
        }
    }

    /// A Rich Text document's picture, changed in the cache by another
    /// program while the window is open, is refused at the next save there:
    /// nothing is written over the file, and the window says which. One held
    /// under an older build's name (16 hex digits) is saved as before.
    /// Before, the save wrote the other picture in the document's.
    #[test]
    fn a_held_picture_changed_in_the_cache_is_refused_at_a_save() {
        if crate::pictures::tests::own_cache("tests::a_held_picture_changed_in_the_cache_is_refused_at_a_save").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.rtf");
        let printer = std::fs::read(PRINTER).unwrap();
        let picture = olo_richtext::Picture { data: printer.clone(), width: 48.0, height: 48.0, alt: "A printer".into() };
        let report = olo_richtext::Document { paragraphs: vec![olo_richtext::Paragraph { picture: Some(picture), ..Default::default() }], ..Default::default() };
        let rtf = olo_richtext::write_rtf(&report).unwrap();
        std::fs::write(&path, &rtf).unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        let held = on(&window, |d, _| d.doc.pictures_in(0..d.doc.text().len()).first().map(|(_, p)| PathBuf::from(&p.path))).expect("its picture held");
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        std::fs::write(&held, other.into_inner()).unwrap();
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "refused");
        assert_eq!(std::fs::read(&path).unwrap(), rtf, "the file was written over with another picture");
        assert!(on(&window, |d, _| d.doc.edited()), "the document isn’t unsaved");
        let name = held.file_name().unwrap().to_string_lossy().into_owned();
        let reason = olo_kit::tr!("The picture “{}” can’t be read. Put its file back or remove it from the document, then save again.", name);
        assert!(says(&olo_kit::tr!("“{}” couldn't be saved. {}", "Report.rtf", reason)), "{:?}", said());
        window.close();
        // Held by an older build, under a name of 16 hex digits.
        let older = crate::pictures::holding().join("0123456789abcdef.png");
        std::fs::write(&older, &printer).unwrap();
        let notes = scratch.path().join("Notes.rtf");
        let window = open(None);
        let (picture, to) = (older.to_string_lossy().into_owned(), notes.clone());
        on(&window, move |d, cx| {
            d.reset(with_pictures(&picture, &picture), 0..0);
            d.save(Some(to), After::Nothing, cx);
        });
        settled(&window, "saved");
        let saved = olo_richtext::read(&notes).expect("a picture an older build held stopped the save");
        assert_eq!(pictures_in(&saved), ["A logo", "A printer"]);
        window.close();
    }

    /// The first item of Document ▸ Language, as the app wrote it.
    fn first_language(d: &DocView) -> String {
        match super::language_menu(d).items.first() {
            Some(olo_kit::menu::MenuItem::Action(a)) => a.english.to_string(),
            _ => String::new(),
        }
    }

    /// What a document is, and where its Save As starts: its mode, the
    /// name proposed, and the first item of its Language menu.
    fn kind_of(window: &WindowHandle<DocView>) -> (String, String, String) {
        on(window, |d, _| (d.mode.id(), d.proposed().1, first_language(d)))
    }

    /// File ▸ New (and Deskbar's and Tracker's new document) makes
    /// Markdown, and New Rich Text a Rich Text document. Each Save As
    /// proposes a name ending as the document would be written: a
    /// styled document of words alone is plain text, one with styles
    /// Rich Text, code its language's.
    #[test]
    fn new_documents_are_markdown_or_rich_text_and_save_under_names_that_say_so() {
        if !own_program("new_documents_are_markdown_or_rich_text_and_save_under_names_that_say_so") {
            return;
        }
        let program_ended = styled_edit();
        to_hub(ToHub::New);
        to_hub(ToHub::NewRich);
        hub(|hub| hub.handle_args(&["--new-window".to_owned()], None));
        let windows: Vec<_> = documents().into_iter().map(|(_, w)| w).collect();
        let s = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
        assert_eq!(kind_of(&windows[0]), s("markdown", "Untitled 1.md", "Plain Text"));
        assert_eq!(kind_of(&windows[1]), s("styled", "Untitled 2.rtf", "Rich Text"));
        assert_eq!(kind_of(&windows[2]), s("markdown", "Untitled 3.md", "Plain Text"));
        let new = &windows[0];
        on(new, |d, _| {
            typed(d, "Agenda");
            d.choose_language("styled");
        });
        assert_eq!(kind_of(new), s("styled", "Untitled 1.txt", "Plain Text"));
        on(new, |d, _| d.doc.restyle(0..6, 0..0, |s| s.bold = true));
        assert_eq!(kind_of(new), s("styled", "Untitled 1.rtf", "Rich Text"));
        on(&windows[2], |d, _| d.choose_language("rust"));
        assert_eq!(kind_of(&windows[2]), s("rust", "Untitled 3.rs", "Plain Text"));
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t end with its last window");
    }

    /// A Word file opened is a copy: nothing of it is unsaved until it is
    /// changed (the file it came from holds it), so it closes without a
    /// question, and still after a reload. Its Save As starts beside that
    /// file, with its name ending as the window would write it: as Rich
    /// Text, or `.md` once it is made Markdown, so a Rich Text file's copy
    /// made Markdown isn't proposed to be written over it. A copy kept by
    /// an older build, which knew none of this, comes back unsaved, as it
    /// did.
    #[test]
    fn a_word_file_opened_is_a_copy_unsaved_only_once_changed() {
        if !own_program("a_word_file_opened_is_a_copy_unsaved_only_once_changed") {
            return;
        }
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_owned();
        let source = dir.join("Report.docx");
        let bold = [Run { len: 6, style: Style { bold: true, ..Style::default() } }];
        std::fs::write(&source, olo_richtext::write_docx(&super::convert::to_rich("Agenda", &bold, &[], Align::Left)).unwrap()).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(source.clone()));
        imported(release, answered);
        let (shown, window) = documents().into_iter().next().expect("the copy’s window");
        assert_eq!(shown, None, "a copy is shown as the file it came from");
        let as_copy = |window: &WindowHandle<DocView>| on(window, |d, _| (d.doc.edited(), d.proposed(), first_language(d)));
        let untouched = (false, (dir.clone(), "Report.rtf".to_owned()), "Rich Text".to_owned());
        assert_eq!(as_copy(&window), untouched);
        // Reloaded, as it was; from an older build, unsaved.
        let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        let reloaded = restored(serde_json::json!([state.clone()]));
        assert_eq!(as_copy(&reloaded.docs[0].window), untouched);
        let mut older = state;
        for field in ["rich", "copied_from", "unsaved", "real_folder", "page_only_here", "page_not_kept_said"] {
            older.as_object_mut().unwrap().remove(field);
        }
        let older = restored(serde_json::json!([older]));
        assert!(on(&older.docs[0].window, |d, _| d.doc.edited()), "a copy from an older build came back saved");
        // Changed, it is unsaved.
        on(&window, |d, _| typed(d, " for Monday"));
        assert!(as_copy(&window).0, "a changed copy isn’t unsaved");
        // Emptied, it is unsaved, and still after a reload; an untitled
        // window whose only change is its header too. A copy of an empty
        // file, not changed, is not.
        let reloaded = |window: &WindowHandle<DocView>| {
            let state: serde_json::Value = serde_json::from_str(&on(window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
            let hub = restored(serde_json::json!([state]));
            on(&hub.docs[0].window, |d, _| (d.doc.text().to_owned(), d.doc.edited()))
        };
        on(&window, |d, _| {
            let all = 0..d.doc.text().len();
            let change = d.doc.replace(all, "", 0..0);
            d.changed(change, 0..0);
        });
        assert_eq!(reloaded(&window), (String::new(), true), "an emptied copy came back saved");
        to_hub(ToHub::New);
        let headed = documents().into_iter().nth(1).expect("a new window").1;
        // (As Header & Footer's OK sets it.)
        on(&headed, |d, _| {
            d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
            d.doc.generation += 1;
        });
        assert_eq!(reloaded(&headed), (String::new(), true), "an untitled window with only a header came back saved");
        std::fs::write(&source, olo_richtext::write_docx(&olo_richtext::Document::default()).unwrap()).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(source.clone()));
        imported(release, answered);
        let empty = documents().into_iter().nth(2).expect("the empty copy’s window").1;
        assert_eq!(reloaded(&empty), (String::new(), false), "a copy of an empty file, not changed, came back unsaved");
        // A Rich Text file StyledEdit saved with Wrap Lines off opens with
        // it off.
        let notes = dir.join("Notes.rtf");
        let plain = [Run { len: 5, style: Style::default() }];
        doc::save_rich(&notes, &olo_richtext::write_rtf(&super::convert::to_rich("Notes", &plain, &[], Align::Left)).unwrap(), false).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(notes));
        imported(release, answered);
        let notes = documents().into_iter().nth(3).expect("the Rich Text copy’s window").1;
        assert!(!on(&notes, |d, _| d.doc.wrap), "Wrap Lines kept beside a Rich Text file wasn’t read");
        // A Rich Text file's copy made Markdown: Save As proposes `.md`
        // beside it, and saved there, the Rich Text file is as it was.
        let report = dir.join("Report.rtf");
        let empty = olo_richtext::write_rtf(&olo_richtext::Document::default()).unwrap();
        std::fs::write(&report, &empty).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(report.clone()));
        imported(release, answered);
        let markdown = documents().into_iter().nth(4).expect("the empty Rich Text copy’s window").1;
        let proposed = on(&markdown, |d, _| {
            d.choose_language("markdown");
            typed(d, "# Agenda");
            d.proposed()
        });
        assert_eq!(proposed, (dir.clone(), "Report.md".to_owned()), "a copy made Markdown was proposed as Rich Text");
        let to = proposed.0.join(&proposed.1);
        on(&markdown, move |d, cx| d.save(Some(to), After::Nothing, cx));
        settled(&markdown, "saved as Markdown");
        assert_eq!(std::fs::read(&report).unwrap(), empty, "the Rich Text file a copy came from was written over");
        assert!(text_in(&dir.join("Report.md")).starts_with("# Agenda"));
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t end with its last window");
    }

    /// A Word, OpenDocument or Rich Text file whose pictures can't be
    /// kept in the cache (a full disk, a folder that can't be written)
    /// isn't opened, and the alert says why. Before, it opened without
    /// them, and its first save left them out with nothing said.
    #[test]
    fn a_document_whose_pictures_cant_be_stored_isnt_opened() {
        const TEST: &str = "a_document_whose_pictures_cant_be_stored_isnt_opened";
        // (In a cache of its own, whose pictures' folder can't be written.)
        if crate::pictures::tests::own_cache(&format!("tests::{TEST}")).is_some() || !own_program(TEST) {
            return;
        }
        let pictures = crate::pictures::holding();
        std::fs::create_dir_all(&pictures).unwrap();
        std::fs::set_permissions(&pictures, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("Report.docx");
        let d = with_pictures(PRINTER, PRINTER);
        std::fs::write(&source, olo_richtext::write_docx(&super::convert::to_rich(d.text(), d.runs(), d.paras(), Align::Left)).unwrap()).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(source));
        imported(release, answered);
        assert!(documents().is_empty(), "opened without its pictures");
        let reason = olo_kit::tr!("Its pictures couldn’t be stored. {}", std::io::Error::from_raw_os_error(libc::EACCES));
        assert!(says(&olo_kit::tr!("“{}” couldn't be imported. {}", "Report.docx", reason)), "{:?}", said());
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t end with its alert");
    }

    /// A window writes its file one save at a time, and closes only over
    /// what it wrote. Each case holds a real writer before it touches
    /// the file and asks for something else meanwhile. A second writer
    /// beside the first could finish first and be overwritten by the
    /// older text. A window that closed while its writer was out lost
    /// what was typed since, or let an upgrade go ahead with the file
    /// half made. A name chosen in Save As that is silently not written
    /// leaves the person thinking they have a copy.
    #[test]
    fn a_window_writes_one_save_at_a_time_and_closes_only_over_what_it_wrote() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "Agenda").unwrap();
            path
        };
        let close_answered = |window: &WindowHandle<DocView>, choice: Unsaved| {
            on(window, move |d, cx| {
                let asked = d.path.clone();
                d.unsaved_answered(asked, After::Close, Some(choice), cx);
            })
        };

        // A slow save, a word typed while it is written, then Close.
        // The writer that is out takes the closing, with no question
        // yet and no second writer. When it answers, the word is
        // unsaved, so the window stays and asks.
        let slow = file("Slow.txt");
        let window = open(Some(&slow));
        settled(&window, "opened");
        let release = hold_next(&window);
        let asked_at_once = on(&window, |d, cx| {
            typed(d, " one");
            d.command("save", cx);
            typed(d, " two");
            d.command("close", cx);
            d.asking
        });
        assert!(!asked_at_once, "closing asked about a document whose save was still being written");
        released(&window, release, "a slow save, closed meanwhile");
        assert_eq!(text_in(&slow), "Agenda one");
        assert_eq!(answer(&window, |d| (d.doc.edited(), d.asking)), Some((true, true)), "the window closed over a word typed while its save was written, or didn’t ask about it");
        // Answered Save: the word is written and the window closes.
        let release = hold_next(&window);
        close_answered(&window, Unsaved::Save);
        released(&window, release, "asked and answered Save");
        assert_eq!(text_in(&slow), "Agenda one two");
        assert!(closed(&window), "the window stayed open after its save was written");

        // The other order: the slow save answers first, then the
        // question is answered Save.
        let window = open(Some(&slow));
        settled(&window, "opened again");
        let release = hold_next(&window);
        on(&window, |d, cx| {
            typed(d, " three");
            d.command("save", cx);
            typed(d, " four");
        });
        released(&window, release, "a slow save");
        let release = hold_next(&window);
        close_answered(&window, Unsaved::Save);
        released(&window, release, "then closed and answered Save");
        assert_eq!(text_in(&slow), "Agenda one two three four");
        assert!(closed(&window));

        // The question open, a Save started, and the question answered
        // Don’t Save while that writer is out: the window waits for the
        // writer all the same, and an upgrade with it.
        let kept = file("Kept.txt");
        let window = open(Some(&kept));
        settled(&window, "opened");
        let guard = on(&window, |d, _| d.saving_said.clone());
        let release = hold_next(&window);
        on(&window, |d, cx| {
            typed(d, " one");
            d.command("save", cx);
        });
        close_answered(&window, Unsaved::DontSave);
        assert_eq!(answer(&window, |d| d.saving()), Some(true), "Don’t Save closed the window over a writer that was out");
        assert!(guard.load(Ordering::Relaxed), "an upgrade wouldn’t wait for the save");
        released(&window, release, "answered Don’t Save while it was written");
        assert_eq!(text_in(&kept), "Agenda one");
        assert!(closed(&window));

        // A writer out, and a name chosen in Save As: the copy isn't
        // written, and StyledEdit says so once. Closing, answered Save,
        // then goes to the writer that is out, and the refusal is still
        // there when the window has closed.
        let (first, copy) = (file("First.txt"), dir.join("Second writer.txt"));
        let window = open(Some(&first));
        settled(&window, "opened");
        let release = hold_next(&window);
        let name = copy.clone();
        on(&window, move |d, cx| {
            typed(d, " one");
            d.command("save", cx);
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
        });
        close_answered(&window, Unsaved::Save);
        assert_eq!(said_times(&super::not_saved_while_busy_said("Second writer.txt")), 1, "{:?}", said());
        released(&window, release, "a name chosen beside a writer");
        assert!(!copy.exists(), "a second writer ran beside the first");
        assert_eq!(text_in(&first), "Agenda one");
        assert!(closed(&window));
        assert_eq!(said_times(&super::not_saved_while_busy_said("Second writer.txt")), 1, "the refusal went with the window that closed: {:?}", said());

        // Nothing unsaved, and a copy being written under another name.
        // The close box, Close and Quit all wait for it, and so does an
        // upgrade. Written, the window closes.
        let (clean, copy) = (file("Clean.txt"), dir.join("Clean copy.txt"));
        let window = open(Some(&clean));
        settled(&window, "opened");
        let guard = on(&window, |d, _| d.saving_said.clone());
        let release = hold_next(&window);
        let name = copy.clone();
        let by_its_box = on(&window, move |d, cx| {
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
            let by_its_box = d.close_requested(cx);
            d.command("close", cx);
            by_its_box
        });
        window.messenger().send(DocMsg::Leave);
        assert!(!by_its_box, "the close box closed the window over a copy that was being written");
        assert_eq!(answer(&window, |d| d.saving()), Some(true), "Close or Quit closed the window over a copy that was being written");
        assert!(guard.load(Ordering::Relaxed), "an upgrade wouldn’t wait for the copy");
        released(&window, release, "closed while a copy was written");
        assert_eq!(text_in(&copy), "Agenda");
        assert!(closed(&window) && !guard.load(Ordering::Relaxed));

        // The same where the copy can't be written (no such folder):
        // the window says so and stays, and an upgrade waits no longer.
        let nowhere = dir.join("No such folder").join("Nowhere.txt");
        let window = open(Some(&clean));
        settled(&window, "opened");
        let guard = on(&window, |d, _| d.saving_said.clone());
        let release = hold_next(&window);
        on(&window, move |d, cx| {
            d.chosen(Purpose::SaveAs(After::Nothing), Some(nowhere), cx);
            d.close_requested(cx);
        });
        released(&window, release, "closed while a copy that fails was written");
        assert_eq!(answer(&window, |d| d.saving()), Some(false), "the window closed over a copy that couldn’t be written");
        assert!(!guard.load(Ordering::Relaxed));
        let not_saved = olo_kit::tr!("“{}” couldn't be saved. {}", "Nowhere.txt", "").to_string();
        assert!(says(not_saved.trim_end()), "{:?}", said());
        window.close();
        close_what_is_left();
    }

    /// A window reads its file one read at a time, never beside a
    /// writer, and an answer about a document it no longer holds changes
    /// nothing. A second read answered after the first erased what was
    /// typed between them. A Revert confirmed for the file a document
    /// had, taken after Save As moved it to another, threw away what
    /// had come into it since. A name chosen in Save As while the file
    /// was read, or after it couldn't be, was dropped without a word.
    #[test]
    fn a_window_reads_its_file_once_at_a_time_and_old_answers_change_nothing() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "Agenda").unwrap();
            path
        };
        let revert_confirmed = |window: &WindowHandle<DocView>, asked: Option<PathBuf>| on(window, move |d, cx| d.revert_confirmed(asked, cx));

        // Revert to Saved, confirmed twice before the read answers: one
        // read serves both (a second, had it started, would have taken
        // the spare hold). What is typed after its answer stays.
        let twice = file("Twice.txt");
        let window = open(Some(&twice));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, " draft"));
        let release = hold_next(&window);
        revert_confirmed(&window, Some(twice.clone()));
        let spare = hold_next(&window);
        revert_confirmed(&window, Some(twice.clone()));
        assert!(on(&window, |d, _| d.held.take().is_some()), "a second read was started beside the first");
        drop(spare);
        released(&window, release, "reverted");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Agenda");
        on(&window, |d, _| typed(d, "s"));
        settled(&window, "typed after the revert");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Agendas", "an answer from a second read erased what was typed after the first");
        window.close();

        // Revert confirmed while a copy is written under another name:
        // nothing is read beside the writer, and the document is the
        // copy's from then, so the Revert is dropped. (Read all the
        // same, the first file's answer found a window on another path
        // and left it reading for good.)
        let (from, to) = (file("From.txt"), dir.join("To.txt"));
        let window = open(Some(&from));
        settled(&window, "opened");
        let release = hold_next(&window);
        let name = to.clone();
        on(&window, move |d, cx| {
            typed(d, " draft");
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
        });
        revert_confirmed(&window, Some(from.clone()));
        released(&window, release, "reverted while a copy was written");
        assert_eq!(on(&window, |d, _| (d.path.clone(), d.loading(), d.doc.text().to_owned())), (Some(to.clone()), false, "Agenda draft".to_owned()));
        assert_eq!((text_in(&from).as_str(), text_in(&to).as_str()), ("Agenda", "Agenda draft"));
        // A picture comes into the copy. Then the two questions that
        // were open about the first file are answered, Revert and Don’t
        // Save: both are about a document this no longer is.
        window.messenger().send(DocMsg::Picture(dir.join("Photo.png"), Some((64, 48)), None, None));
        let with_picture = on(&window, |d, _| (d.doc.text().to_owned(), d.doc.generation, d.doc.edited()));
        assert!(with_picture.2, "the picture didn’t come into the document");
        let asked = Some(from.clone());
        on(&window, move |d, cx| {
            d.revert_confirmed(asked.clone(), cx);
            d.unsaved_answered(asked, After::Close, Some(Unsaved::DontSave), cx);
        });
        assert_eq!(
            answer(&window, |d| (d.doc.text().to_owned(), d.doc.generation, d.doc.edited(), d.loading())),
            Some((with_picture.0, with_picture.1, true, false)),
            "an answer about the file the document had threw away what came into the one it has"
        );
        window.close();

        // A name chosen in Save As while the file is read again isn't
        // written, and StyledEdit says it was still reading. The read
        // then fails (its folder can't be searched any more) and the
        // window, still open with the text it had, waits for the app
        // to close it. A name chosen in Save As or in Export in that
        // moment is refused too, and the alert says the file couldn't
        // be read: it is no longer being read, and the window isn't
        // empty. Nothing is written or held for an upgrade. (Skipped
        // for an account that may search any folder.)
        let shut = dir.join("Shut");
        std::fs::create_dir(&shut).unwrap();
        let inside = shut.join("Inside.txt");
        std::fs::write(&inside, "Agenda").unwrap();
        let window = open(Some(&inside));
        settled(&window, "opened");
        let guard = on(&window, |d, _| d.saving_said.clone());
        let release = hold_next(&window);
        let (during, after, exported) = (dir.join("During the read.txt"), dir.join("After it failed.txt"), dir.join("Exported after it failed.md"));
        let (again, name) = (inside.clone(), during.clone());
        on(&window, move |d, cx| {
            d.load(again, cx);
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
        });
        searchable(&shut, false);
        if std::fs::metadata(&inside).is_err() {
            released(&window, release, "a read that fails");
            let (name, export) = (after.clone(), exported.clone());
            let waiting = on(&window, move |d, cx| {
                d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
                d.chosen(Purpose::Export(Format::Markdown), Some(export), cx);
                matches!(d.work, Work::Closing)
            });
            assert!(waiting, "the window wasn’t waiting to be closed after its read failed");
            let times = [
                said_times(&super::not_saved_while_busy_said("During the read.txt")),
                said_times(&super::not_saved_unread_said("After it failed.txt")),
                said_times(&super::not_exported_unread_said("Exported after it failed.md")),
            ];
            assert_eq!(times, [1, 1, 1], "{:?}", said());
            let alerts = ["After it failed.txt", "Exported after it failed.md"].map(|name| said().iter().filter(|said| said.contains(name)).count());
            assert_eq!(alerts, [1, 1], "a name refused after the read failed was given a second explanation: {:?}", said());
            window.messenger().send(DocMsg::Close);
            assert!(closed(&window));
            assert!(!during.exists() && !after.exists() && !exported.exists(), "a copy was written from a document whose file was being read, or couldn’t be");
            assert!(!guard.load(Ordering::Relaxed));
        } else {
            drop(release);
            window.close();
        }
        searchable(&shut, true);

        // A copy exported while the file is first read. The window holds
        // an empty document then, and the export wrote that over the
        // file named: the document's own, here. The Export commands are
        // greyed meanwhile, and a name chosen in an Export panel that
        // was already open isn't written: StyledEdit says so once.
        let original = file("Exported.txt");
        let (window, release) = open_reading(&original);
        let name = original.clone();
        let greyed = on(&window, move |d, cx| {
            let greyed = ["pdf", "docx", "odt", "rtf", "md", "html"].map(|format| !d.may_run(&format!("export:{format}")));
            d.chosen(Purpose::Export(Format::Markdown), Some(name), cx);
            greyed
        });
        assert_eq!(greyed, [true; 6], "an export could be asked for while the file was read");
        released(&window, release, "an export during the first read");
        assert_eq!(said_times(&super::not_exported_said("Exported.txt")), 1, "{:?}", said());
        assert_eq!(text_in(&original), "Agenda", "an export made while the file was read was written over it");
        assert!(on(&window, |d, _| d.may_run("export:md") && d.doc.text() == "Agenda"), "the document read can't be exported");
        window.close();
        close_what_is_left();
    }

    /// Paste in a styled document takes a picture only when StyledEdit
    /// can read it, and keeps the text that came with it. An empty picture
    /// or a drawing (SVG) offered beside text pastes the text. So does a
    /// picture whose header reads but whose pixels don't, found on the
    /// paste's worker before it goes in. That text goes in as Paste puts
    /// text, and one put in a table's cells keeps them. An empty text is
    /// none: the selection stays and the alert says why. A picture pasted
    /// again, or twice at once, is decoded once, and one whose held file
    /// was cut short since is held again whole and goes in.
    #[test]
    fn a_picture_styled_edit_cant_read_pastes_the_text_that_came_with_it() {
        // (The paste's worker keeps the picture in the cache: this runs in
        // a cache of its own.)
        if let Some(dir) = crate::pictures::tests::own_cache("tests::a_picture_styled_edit_cant_read_pastes_the_text_that_came_with_it") {
            assert_eq!(crate::pictures::tests::held_in(&dir), 3, "the three pictures pasted, kept in their own cache");
            return;
        }
        use olo_kit::{ClipboardData, ClipboardString, Image, ImageFormat};
        use std::time::Instant;
        // (The lint's program, which the alert is read from.)
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        settled(&window, "opened");
        let cells = || Some("cells as text".to_owned());
        let paste = |picture: ClipboardEntry| {
            let item = ClipboardItem::from_entries(vec![picture, ClipboardEntry::String(ClipboardString::new("cells as text".into()))]);
            on(&window, move |d, cx| {
                let mut text = None;
                d.editor(0, cx, &mut |_, doc, _| text = doc.paste(&item, 0..0));
                (text, d.pasted.take())
            })
        };
        let empty = ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, Vec::new()));
        assert_eq!(paste(empty), (cells(), None), "an empty picture");
        let drawing = ClipboardEntry::Data(ClipboardData { mime: "image/svg+xml".into(), bytes: b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..].into() });
        assert_eq!(paste(drawing), (cells(), None), "a drawing");
        let png = b"\x89PNG\r\n\x1a\nthe rest".to_vec();
        assert_eq!(paste(ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, png.clone()))), (None, Some((png, cells()))), "a picture");

        // A BMP whose header reads (4 × 4) and whose pixels aren't there,
        // given to the paste's worker as a Paste does: its text goes in.
        let mut bmp = b"BM".to_vec();
        for v in [102u32, 0, 54, 40, 4, 4] {
            bmp.extend(v.to_le_bytes());
        }
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(24u16.to_le_bytes());
        bmp.extend([0u8; 24]);
        let before = on(&window, move |d, cx| {
            d.pasted = Some((bmp, cells()));
            d.edited(0, cx);
            d.doc.generation
        });
        let until = Instant::now() + HANG_GUARD;
        while on(&window, |d, _| d.doc.generation) == before {
            assert!(Instant::now() < until, "hit the hang guard waiting for the paste's worker");
        }
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "cells as text", "a picture whose pixels can't be read");

        // A picture pasted twice at once, then again: each paste puts it
        // in, and it's decoded once.
        let png_of = |rgba: [u8; 4]| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 4, image::Rgba(rgba))).write_to(&mut png, image::ImageFormat::Png).unwrap();
            png.into_inner()
        };
        let png = png_of([0, 160, 80, 255]);
        let decoded = || crate::pictures::tests::DECODED.load(std::sync::atomic::Ordering::Relaxed);
        let before = decoded();
        let paste_png = |png: &[u8], times: usize| {
            let png = png.to_vec();
            on(&window, move |d, cx| {
                for _ in 0..times {
                    d.pasted = Some((png.clone(), cells()));
                    d.edited(0, cx);
                }
            });
        };
        let until_pasted = |what: &str, done: fn(&DocView) -> bool| {
            let until = Instant::now() + HANG_GUARD;
            while !on(&window, move |d, _| done(d)) {
                assert!(Instant::now() < until, "hit the hang guard waiting for {what}");
            }
        };
        let keep_only_cells = || {
            on(&window, |d, _| {
                let (from, to) = ("cells as text".len(), d.doc.text().len());
                let change = d.doc.replace(from..to, "", from..from);
                d.changed(change, from..from);
            })
        };
        paste_png(&png, 2);
        until_pasted("two pictures pasted", |d| d.doc.pictures_in(0..d.doc.text().len()).len() >= 2);
        paste_png(&png, 1);
        until_pasted("three pictures pasted", |d| d.doc.pictures_in(0..d.doc.text().len()).len() >= 3);
        assert_eq!(decoded() - before, 1, "a picture pasted twice at once, then again, decoded again");
        keep_only_cells();

        // A picture whose held file was cut short since it was held is held
        // again whole when pasted, and goes in, not its text.
        let red = png_of([200, 40, 40, 255]);
        let held = crate::pictures::hold(&red).expect("a picture held");
        std::fs::write(&held, &red[..red.len() / 2]).unwrap();
        paste_png(&red, 1);
        until_pasted("a picture held again", |d| d.doc.pictures_in(0..d.doc.text().len()).len() == 1);
        assert!(!on(&window, |d, _| d.doc.text().contains("cells as textcells as text")), "the text of a picture held again went in");
        assert_eq!(std::fs::read(&held).unwrap(), red, "the picture wasn’t held again whole");
        keep_only_cells();

        // An empty text is no text: the selection stays, and the alert
        // says why nothing went in.
        let unread = || PathBuf::from("/nonexistent/0123456789abcdef.png");
        on(&window, |d, _| d.editor.select(d.doc.text(), 0..d.doc.text().len()));
        window.messenger().send(DocMsg::Picture(unread(), None, Some(String::new()), None));
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "cells as text", "an empty text took the selection away");
        assert!(says("isn't a picture StyledEdit can read"), "nothing went in, and nothing said why: {:?}", said());
        window.close();

        // Text put across a table's first cell and its tab keeps the
        // cells: its newline is a space, and the tab stays.
        let table = open(None);
        settled(&table, "opened");
        let counts = |t: &str| (t.matches('\t').count(), t.matches('\n').count());
        assert!(on(&table, |d, cx| d.command("table:insert", cx)), "no table inserted");
        // (The editor knows a table's cells from its layout: drawn, as the
        // table is before anyone pastes in it.)
        let (drawn, laid) = mpsc::channel();
        table.with(move |cx| {
            cx.flush_then(move |_| {
                let _ = drawn.send(());
            })
        });
        laid.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the table to be drawn");
        let before = on(&table, move |d, _| {
            let first = d.doc.text().find('\t').expect("a table's cells");
            d.editor.select(d.doc.text(), 0..first + 1);
            counts(d.doc.text())
        });
        table.messenger().send(DocMsg::Picture(unread(), None, Some("x\ny".into()), None));
        assert_eq!(on(&table, move |d, _| (counts(d.doc.text()), d.doc.text().contains("x y"))), (before, true), "text pasted in a table's cells broke them");
        table.close();
        close_what_is_left();
    }

    /// A document's panels close with its window, and a name chosen in
    /// one is handled exactly once, whichever comes first: the name or
    /// the window's closing. A panel is a window on a looper of its own.
    /// A Save As panel stayed open when its document closed, and a name
    /// chosen in it then went to a window that had gone: nothing was
    /// written and nothing was said. A name chosen as the window closed
    /// waited in the window's queue behind the close, and was dropped
    /// the same way.
    #[test]
    fn a_documents_panels_close_with_it_and_a_name_chosen_is_handled_once() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        // A document with unsaved typing and its Save As panel open. The
        // panel offers the document's own name.
        let with_panel = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "Agenda").unwrap();
            let window = open(Some(&path));
            settled(&window, "opened");
            let panel = on(&window, |d, cx| {
                typed(d, " one");
                d.ask_panel(Purpose::SaveAs(After::Nothing), cx);
                match &d.panels.last().expect("the panel it opened").window {
                    PanelWindow::File(panel) => panel.clone(),
                    PanelWindow::Print(_) => unreachable!("a file panel was asked for"),
                }
            });
            (path, window, panel)
        };
        // (These documents are idle: the alert says the document closed,
        // not that it was being read or saved.)
        let refused = |name: &str| said_times(&super::not_saved_closed_said(name));

        // The window closes with its panel open: the panel closes too.
        // The cancellation the closing panel sends says nothing.
        let (path, window, panel) = with_panel("Closes.txt");
        window.close();
        ended(&panel, "a panel whose document closed");
        assert_eq!(refused("Closes.txt"), 0, "{:?}", said());
        assert_eq!(text_in(&path), "Agenda");

        // The window closes first. The name is chosen in a panel that
        // hasn't yet taken the window's request to close.
        let (path, window, panel) = with_panel("Window first.txt");
        let go = paused(&panel);
        choose(&panel);
        window.close();
        ended(&window, "a document closed with its panel stopped");
        let _ = go.send(());
        ended(&panel, "a panel that chose a name after its document closed");
        assert_eq!(refused("Window first.txt"), 1, "{:?}", said());
        assert_eq!(text_in(&path), "Agenda");

        // The name is chosen first. The window's close is ahead of it in
        // the window's queue.
        let (path, window, panel) = with_panel("Name first.txt");
        let go = paused(&window);
        window.close();
        choose(&panel);
        ended(&panel, "a panel that chose a name");
        let _ = go.send(());
        ended(&window, "a document closed ahead of a chosen name");
        assert_eq!(refused("Name first.txt"), 1, "{:?}", said());
        assert_eq!(text_in(&path), "Agenda");
        close_what_is_left();
    }

    /// StyledEdit keeps no window of its own: it ends when its last
    /// window closes. A name refused in Save As as the last document
    /// closes is said in an alert of the app's, which keeps StyledEdit
    /// running until it is answered. Said in an alert of the document's,
    /// it closed with the document and nobody read it.
    ///
    /// (A program of the test's own: `own_program`.)
    #[test]
    fn a_refused_name_is_still_said_when_the_last_document_has_closed() {
        if !own_program("a_refused_name_is_still_said_when_the_last_document_has_closed") {
            return;
        }
        let program_ended = olo_kit::lint::program_that_ends(|_| {});
        let scratch = tempfile::tempdir().unwrap();
        let (path, copy) = (scratch.path().join("Last.txt"), scratch.path().join("Copy.txt"));
        std::fs::write(&path, "Agenda").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        let release = hold_next(&window);
        let name = copy.clone();
        on(&window, move |d, cx| {
            typed(d, " one");
            d.command("save", cx);
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
            d.leave(After::Close, cx);
        });
        released(&window, release, "the last document's save");
        ended(&window, "the last document closing");
        assert_eq!(said_times(&super::not_saved_while_busy_said("Copy.txt")), 1, "the refusal went with the last document: {:?}", said());
        assert!(!olo_kit::is_quitting() && olo_kit::window_count() == 1, "StyledEdit is ending with the refusal unread");
        assert!(!copy.exists());
        assert_eq!(text_in(&path), "Agenda one");

        // Quit closes the alert, and StyledEdit ends.
        olo_kit::close_all_and_quit();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit ran on with no window open");
    }

    /// A file chosen in Import as the last document closes still opens
    /// as a document, and one that can't be read is still said. The file
    /// is read on a worker, and StyledEdit ends with its last window: it
    /// ended before the worker answered, so nothing opened and nothing
    /// was said. StyledEdit expects the window from the moment it starts
    /// the read (`Hub::import`).
    #[test]
    fn a_file_imported_as_the_last_document_closes_opens_or_is_said_not_to() {
        if !own_program("a_file_imported_as_the_last_document_closes_opens_or_is_said_not_to") {
            return;
        }
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (last, notes, missing) = (dir.join("Last.txt"), dir.join("Notes.md"), dir.join("Missing.md"));
        std::fs::write(&last, "Agenda").unwrap();
        std::fs::write(&notes, "Minutes").unwrap();

        // Notes.md is chosen in Import as Last.txt, the only document,
        // closes. The read is held, and StyledEdit runs on for it.
        let window = opened(&last);
        let (release, answered) = hold_import();
        chosen_as_it_closed(&window, Purpose::Import, &notes);
        assert_eq!(files(&documents()), [], "the closed document is still listed");
        assert!(!olo_kit::is_quitting() && olo_kit::window_count() == 1, "StyledEdit is ending with a file being imported");
        imported(release, answered);
        let documents_now = documents();
        assert_eq!(files(&documents_now), [None], "the file imported as the last document closed opened no document");
        let document = documents_now[0].1.clone();
        assert_eq!(on(&document, |d, _| d.doc.text().to_owned()), "Minutes");
        assert_eq!(olo_kit::window_count(), 1, "the document counts once: the window StyledEdit expected is given back");

        // The same with a file that can't be read: the alert says so,
        // and StyledEdit runs on for it. (Last.txt is opened again for
        // its panel, which lists the folder of the document it belongs
        // to, and the imported document closes first.)
        let window = opened(&last);
        document.close();
        ended(&document, "the imported document closing");
        let (release, answered) = hold_import();
        chosen_as_it_closed(&window, Purpose::Import, &missing);
        assert_eq!(files(&documents()), [], "the closed documents are still listed");
        imported(release, answered);
        let why = std::fs::read(&missing).unwrap_err().to_string();
        let not_imported = olo_kit::tr!("“{}” couldn't be imported. {}", "Missing.md", why).to_string();
        assert_eq!(said_times(&not_imported), 1, "{:?}", said());
        assert!(!olo_kit::is_quitting() && olo_kit::window_count() == 1, "StyledEdit is ending with the alert unread");

        // Quit closes the alert, and StyledEdit ends.
        olo_kit::close_all_and_quit();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit ran on with no window open");
    }

    /// A file chosen in Open as its own document closes is shown again,
    /// in a new window. The app heard of the choice before it heard that
    /// the document had closed: it found the file open, brought the
    /// closing window forward, and no window showed the file. Chosen as
    /// another document closes, a file that is open keeps its window and
    /// gets no second one.
    #[test]
    fn a_file_chosen_in_open_as_its_document_closes_is_shown_again() {
        if !own_program("a_file_chosen_in_open_as_its_document_closes_is_shown_again") {
            return;
        }
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (agenda, budget) = (dir.join("Agenda.txt"), dir.join("Budget.txt"));
        std::fs::write(&agenda, "Agenda").unwrap();
        std::fs::write(&budget, "Budget").unwrap();

        // Agenda.txt is chosen in its own document's Open panel as that
        // document, the only one, closes.
        let first = opened(&agenda);
        chosen_as_it_closed(&first, Purpose::Open, &agenda);
        let documents_now = documents();
        assert_eq!(files(&documents_now), [Some(agenda.clone())], "no window shows the file chosen as its document closed");
        let again = documents_now[0].1.clone();
        settled(&again, "opened again");
        assert_eq!(on(&again, |d, _| d.doc.text().to_owned()), "Agenda");
        assert_eq!(olo_kit::window_count(), 1);

        // Agenda.txt is chosen in Budget.txt's Open panel as Budget.txt
        // closes: the window that shows Agenda.txt is the one there is.
        let other = opened(&budget);
        chosen_as_it_closed(&other, Purpose::Open, &agenda);
        let documents_now = documents();
        assert_eq!(files(&documents_now), [Some(agenda.clone())], "a file that was open was opened a second time, or lost its window");
        assert!(documents_now[0].1.id() == again.id() && !closed(&again), "the file's window was replaced");
        assert_eq!(olo_kit::window_count(), 1);

        // StyledEdit still ends with its last document.
        again.close();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit ran on with no window open");
    }

    /// A file whose stored styles can't be read shows as plain text that
    /// can't be changed, and says why, by whichever road it comes in:
    /// opened, read again after another program wrote it, and in a
    /// window restored by an upgrade (with unsaved changes too, which
    /// isn't read from its file). Changed and saved, the document would
    /// replace what is left of the styles with none.
    #[test]
    fn a_file_whose_styles_cant_be_read_is_read_only_by_every_road_it_comes_in() {
        let _lint = olo_kit::lint::Lint::new();
        // (Where the disk keeps attributes: the account's own folder.)
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();

        // Opened.
        let path = damaged(dir, "Opened.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        assert_kept_as_read(&window, "opened");
        assert!(says(&alert_about("Opened.txt")), "{:?}", said());
        // Save writes nothing to it: it asks where instead.
        assert!(!on(&window, |d, cx| {
            d.command("save", cx);
            d.saving()
        }));
        window.close();

        // Read whole, then another program tears its stored styles and
        // nothing else: the file's text, length and time of writing are
        // as they were. Then the same program mends them.
        let path = styled(dir, "Rewritten.txt");
        let window = open(Some(&path));
        settled(&window, "read whole");
        assert!(!says(tr("Styles unreadable")), "a file read whole is said to be unreadable: {:?}", said());
        // (Header & Footer is opened while the document can be changed.)
        on(&window, |d, cx| d.open_margins(cx));
        doc::testing::damage_styles(&path);
        window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
        settled(&window, "its styles torn by another program");
        // What was begun before finishes now: the picture chosen in
        // Insert Picture arrives, and OK is pressed in Header & Footer.
        // Neither changes a document that can't be changed any more.
        window.messenger().send(DocMsg::Picture(dir.join("Photo.png"), Some((64, 48)), None, None));
        on(&window, |d, cx| {
            let margins = d.margins.expect("Header & Footer is open");
            margins.update(cx, |m, cx| m.done(true, cx));
        });
        assert_kept_as_read(&window, "its styles torn by another program");
        assert!(on(&window, |d, _| !d.doc.edited()), "a header and footer were set on a document that can’t be changed");
        assert!(says(&alert_about("Rewritten.txt")), "{:?}", said());
        // (The same bit turned back: the styles are whole again.)
        doc::testing::damage_styles(&path);
        window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
        settled(&window, "its styles mended by another program");
        assert!(!says(&read_only_said()), "its styles mended, the document still can’t be changed: {:?}", said());
        assert!(on(&window, |d, _| d.doc.runs().iter().any(|run| run.style.bold)), "its styles mended, the document doesn’t show them");
        assert!(can_be_changed(&window), "its styles mended, the document still can’t be changed");
        window.close();

        // Restored, as a build from before this one saved its windows:
        // one with nothing unsaved, one with unsaved changes.
        let (clean, edited) = (damaged(dir, "Clean.txt"), damaged(dir, "Edited.txt"));
        let hub = restored(serde_json::json!([saved_window(&clean, false, false), unsaved_over(&edited, false)]));
        for (open, road) in hub.docs.iter().zip(["restored", "restored with unsaved changes"]) {
            settled(&open.window, road);
            assert_kept_as_read(&open.window, road);
        }
        assert!(says(&alert_about("Clean.txt")) && says(&alert_about("Edited.txt")), "{:?}", said());
        // The unsaved changes are still there to be saved somewhere else.
        assert!(on(&hub.docs[1].window, |d, _| d.doc.edited()));
        for open in &hub.docs {
            open.window.close();
        }

        // Restored with unsaved changes over a file that can't be opened
        // to look at its styles (it may be written, not read), which the
        // window knew to be unreadable. Not having looked is no proof
        // that they can be read now: the window stays as it was, and
        // its Save writes nothing to the file. (An account that may
        // open any file, as root may, gets an answer instead.)
        let locked = damaged(dir, "Locked.txt");
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o200)).unwrap();
        if std::fs::File::open(&locked).is_err() {
            let hub = restored(serde_json::json!([unsaved_over(&locked, true)]));
            let window = &hub.docs[0].window;
            settled(window, "restored over a file that can’t be looked at");
            assert_kept_as_read(window, "restored over a file that can’t be looked at");
            assert!(!says(&alert_about("Locked.txt")), "what the window said before the upgrade is said again: {:?}", said());
            assert!(!on(window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            window.close();
            // The same of one whose styles the window knew nothing
            // against: it can't be changed, and nothing is said of
            // styles nobody looked at.
            let hub = restored(serde_json::json!([unsaved_over(&locked, false)]));
            let window = &hub.docs[0].window;
            settled(window, "restored over a file that was never looked at");
            assert!(!can_be_changed(window), "a file that couldn’t be looked at can be changed and saved in place");
            assert!(says(&read_only_said()) && !says(tr("Styles unreadable")), "{:?}", said());
            window.close();
        }

        // Restored with unsaved changes over a path that has become a
        // pipe nobody writes to: looking at its styles ends (opening
        // such a pipe to read waits for a writer), and the window is as
        // it was, its Save not held back for good.
        let pipe = dir.join("Pipe.txt");
        let name = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(pipe.as_os_str())).unwrap();
        // SAFETY: `name` is a NUL-terminated path that lives past the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
        let hub = restored(serde_json::json!([unsaved_over(&pipe, false)]));
        let window = &hub.docs[0].window;
        settled(window, "restored over a pipe");
        assert!(on(window, |d, _| d.doc.edited() && !d.styles_unreadable));
        assert!(can_be_changed(window), "a window over a pipe can’t be changed");
        window.close();

        // Restored with unsaved changes, its file not looked at yet (the
        // answer is held here, and given by the test): Save writes
        // nothing to the file, and asks where. Once the file is known
        // to be whole, Save writes it.
        let unlooked = styled(dir, "Unlooked.txt");
        let stored = std::fs::read(&unlooked).unwrap();
        let hub = restored(serde_json::json!([unsaved_over(&unlooked, false)]));
        let window = &hub.docs[0].window;
        settled(window, "restored over a whole file");
        on(window, |d, cx| {
            let change = d.doc.replace(0..0, "New ", 0..0);
            d.changed(change, 4..4);
            d.checking_styles = true;
            d.command("save", cx);
        });
        assert!(on(window, |d, _| !d.saving() && d.doc.edited()), "Save wrote a file whose styles hadn’t been looked at");
        assert_eq!(std::fs::read(&unlooked).unwrap(), stored);
        let path = unlooked.clone();
        // The answer comes while Save As is open: it saves nothing by
        // itself. The next Save writes the file.
        on(window, move |d, cx| d.styles_looked_at(path.clone(), stamp(&path), Ok(false), cx));
        assert!(on(window, |d, _| !d.saving() && d.doc.edited()), "the answer about the file saved the document by itself");
        assert_eq!(std::fs::read(&unlooked).unwrap(), stored);
        on(window, |d, cx| {
            d.command("save", cx);
        });
        settled(window, "saved once its file was looked at");
        assert_eq!(text_in(&unlooked), "New Agenda");
        window.close();

        // The answer about a restored window's styles, overtaken. The
        // worker found them whole (its answer is held here), another
        // program tore them, and then the answer came. Changes aren't
        // followed under unsaved work, so the window must not go by an
        // answer about a file that has changed since: it looks again,
        // Save asking where meanwhile, and ends read-only. Then the
        // other way: torn when looked at, mended when the answer came.
        let stale = styled(dir, "Stale.txt");
        let hub = restored(serde_json::json!([unsaved_over(&stale, false)]));
        let window = &hub.docs[0].window;
        settled(window, "restored over a whole file");
        let (path, looked_at) = (stale.clone(), stamp(&stale));
        doc::testing::damage_styles(&stale);
        window.messenger().send(DocMsg::OnDisk(vec![stale.clone()]));
        let asked_where = on(window, move |d, cx| {
            d.checking_styles = true;
            d.styles_looked_at(path, looked_at, Ok(false), cx);
            d.command("save", cx);
            !d.saving()
        });
        assert!(asked_where, "an answer older than the file let Save write over styles nobody had looked at");
        settled(window, "its styles torn before the answer came");
        assert_kept_as_read(window, "its styles torn before the answer came");
        assert!(says(&alert_about("Stale.txt")) && on(window, |d, _| d.doc.edited()), "{:?}", said());
        let (path, looked_at) = (stale.clone(), stamp(&stale));
        doc::testing::damage_styles(&stale);
        on(window, move |d, cx| {
            d.checking_styles = true;
            d.styles_looked_at(path, looked_at, Ok(true), cx);
        });
        settled(window, "its styles mended before the answer came");
        on(window, |d, cx| {
            d.command("save", cx);
        });
        settled(window, "saved to its file once its styles were whole");
        assert_eq!(on(window, |d, _| (d.doc.edited(), d.path.clone())), (false, Some(stale)), "mended before the answer came, the window still can’t save to its file");
        window.close();

        // A read that found nothing, overtaken the same way. The read
        // is under way (a new document's first, or a Revert's over
        // unsaved work), a file with torn styles is put at its path,
        // and then the read's answer comes: nothing was there. Told of
        // the change while it read, the window left it for the read.
        // It must show that file, not a new document that a Save would
        // write over it.
        for unsaved in [false, true] {
            let road = if unsaved { "a file put there during a Revert’s read" } else { "a file put there during a first read" };
            let appeared = dir.join(if unsaved { "Reverted.txt" } else { "Appeared.txt" });
            let window = open(Some(&appeared));
            settled(&window, "opened where nothing is");
            on(&window, move |d, _| {
                if unsaved {
                    let change = d.doc.replace(0..0, "Draft", 0..0);
                    d.changed(change, 5..5);
                }
                // (The read under way, its answer held here.)
                d.work = Work::Reading(d.path.clone().unwrap());
            });
            damaged(dir, appeared.file_name().unwrap().to_str().unwrap());
            let stored = std::fs::read(&appeared).unwrap();
            window.messenger().send(DocMsg::OnDisk(vec![appeared.clone()]));
            window.messenger().send(DocMsg::Loaded(appeared.clone(), Stamp::Missing, Err(std::io::ErrorKind::NotFound.into())));
            settled(&window, road);
            assert_kept_as_read(&window, road);
            assert!(says(&alert_about(&super::file_name(&appeared))), "{road}: {:?}", said());
            assert!(!on(&window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            assert_eq!(std::fs::read(&appeared).unwrap(), stored, "{road}");
            window.close();
        }

        // A read that was overtaken: another program tore the styles
        // after the worker read the file and before the window took
        // its answer. The window must not pair what was read before
        // with the file as it is after. Then the same the other way,
        // the styles mended after a read of the torn file.
        let overtaken = styled(dir, "Overtaken.txt");
        let window = open(Some(&overtaken));
        settled(&window, "read whole");
        let (read_at, read) = (stamp(&overtaken), doc::load(&overtaken).map(Box::new));
        doc::testing::damage_styles(&overtaken);
        reading(&window);
        window.messenger().send(DocMsg::Loaded(overtaken.clone(), read_at, read));
        settled(&window, "torn after it was read");
        assert_kept_as_read(&window, "torn after it was read");
        assert!(says(&alert_about("Overtaken.txt")), "{:?}", said());
        let (read_at, read) = (stamp(&overtaken), doc::load(&overtaken).map(Box::new));
        doc::testing::damage_styles(&overtaken);
        reading(&window);
        window.messenger().send(DocMsg::Loaded(overtaken.clone(), read_at, read));
        settled(&window, "mended after it was read");
        assert!(on(&window, |d, _| d.doc.runs().iter().any(|run| run.style.bold)), "mended after it was read, the document doesn’t show its styles");
        assert!(can_be_changed(&window), "mended after it was read, the document still can’t be changed");
        window.close();

        // Restored with nothing unsaved, known to be unreadable, while
        // a folder on the way to it can't be searched: the file is
        // there and couldn't be opened, which is not a new document.
        // With the folder open again, nothing typed and no Save can
        // replace the file. (Skipped for an account that may search
        // any folder, as root may.)
        let shut = dir.join("Shut");
        std::fs::create_dir(&shut).unwrap();
        let inside = damaged(&shut, "Inside.txt");
        let stored = std::fs::read(&inside).unwrap();
        searchable(&shut, false);
        if std::fs::metadata(&inside).is_err() {
            let hub = restored(serde_json::json!([saved_window(&inside, false, true)]));
            let window = &hub.docs[0].window;
            settled(window, "restored where its folder can’t be searched");
            searchable(&shut, true);
            assert!(!can_be_changed(window), "a file that couldn’t be opened became a new document that can be changed");
            assert!(!on(window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            assert_eq!(std::fs::read(&inside).unwrap(), stored);
            window.close();

            // An answer that nothing was there, which can't be checked
            // when it comes: a file was put at the path and the folder
            // shut. Not being able to look is not the file being
            // missing, so this is no new document either.
            let late = shut.join("Late.txt");
            let window = open(Some(&late));
            settled(&window, "opened where nothing is");
            reading(&window);
            damaged(&shut, "Late.txt");
            searchable(&shut, false);
            window.messenger().send(DocMsg::Loaded(late.clone(), Stamp::Missing, Err(std::io::ErrorKind::NotFound.into())));
            settled(&window, "nothing there, then a folder that can’t be searched");
            searchable(&shut, true);
            assert!(!can_be_changed(&window), "an answer that couldn’t be checked made a new document that can be changed");
            window.close();

            // The same of a restored window's styles: the worker found
            // no file, one with torn styles was put there and the
            // folder shut before its answer came. Open again, the
            // window can't write that file.
            let hidden = shut.join("Hidden.txt");
            let hub = restored(serde_json::json!([unsaved_over(&hidden, false)]));
            let window = &hub.docs[0].window;
            settled(window, "restored where nothing is");
            damaged(&shut, "Hidden.txt");
            let stored = std::fs::read(&hidden).unwrap();
            searchable(&shut, false);
            let path = hidden.clone();
            on(window, move |d, cx| {
                d.checking_styles = true;
                d.styles_looked_at(path, Stamp::Missing, Ok(false), cx);
            });
            searchable(&shut, true);
            assert!(!can_be_changed(window), "an answer about styles that couldn’t be checked left the file writable");
            assert!(!on(window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            assert_eq!(std::fs::read(&hidden).unwrap(), stored);
            window.close();
        }
        searchable(&shut, true);
    }

    /// What the menus show greyed does nothing by any other road. An
    /// agent gives a command by name, with no menu to stop it: Save
    /// while the file is still being read would write an empty document
    /// over it, and a spelling command about a word that is no longer
    /// the text at its place would change other text, or cut a letter
    /// in half and take the app down. (A document that can't be changed
    /// is covered where the roads are: `can_be_changed`.)
    #[test]
    fn a_command_the_menus_show_greyed_does_nothing_when_an_agent_gives_it() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();

        // Save, given in the same turn that starts the read.
        let loading = damaged(dir, "Loading.txt");
        let stored = std::fs::read(&loading).unwrap();
        let (tx, taken) = mpsc::channel();
        let path = loading.clone();
        let window = olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| {
            let mut d = DocView::new(1, shared(), Some(path.clone()), 1, cx);
            d.load(path, cx);
            let _ = tx.send(d.command("save", cx));
            d
        });
        settled(&window, "saved while it was read");
        assert_eq!(std::fs::read(&loading).unwrap(), stored, "a Save while the file was being read wrote over it");
        assert_eq!(taken.recv_timeout(HANG_GUARD).ok(), Some(false), "the Save was refused, and the agent heard it was taken");
        window.close();

        // The misspelled word last right-clicked, “teh” at the start,
        // as the right-click leaves it. Then the text changes under it.
        let misspelled = || Some(Misspelled { at: 0..3, word: "teh".into(), guesses: vec!["the".into()] });
        let spelling = dir.join("Spelling.txt");
        std::fs::write(&spelling, "teh cat").unwrap();
        let window = open(Some(&spelling));
        settled(&window, "opened");
        // By an edit: a letter typed before it.
        let after_edit = on(&window, move |d, cx| {
            d.spell = misspelled();
            let change = d.doc.replace(0..0, "x", 0..0);
            d.changed(change, 1..1);
            let taken = [d.command("spell:0", cx), d.command("spell:learn", cx)];
            (taken, d.doc.text().to_owned())
        });
        assert_eq!(after_edit, ([false, false], "xteh cat".to_owned()), "a guess for a word that has moved went into the text");
        window.close();
        // By a reload: another program writes “abé” over the file, and
        // the word's end is now inside its last letter.
        let window = open(Some(&spelling));
        settled(&window, "opened again");
        on(&window, move |d, _| d.spell = misspelled());
        std::fs::write(&spelling, "abé").unwrap();
        window.messenger().send(DocMsg::OnDisk(vec![spelling.clone()]));
        settled(&window, "written by another program");
        let (tx, rx) = mpsc::channel();
        window.update(move |d, cx| {
            let _ = tx.send((d.command("spell:learn", cx), d.command("spell:0", cx), d.doc.text().to_owned()));
        });
        assert_eq!(rx.recv_timeout(HANG_GUARD).ok(), Some((false, false, "abé".to_owned())), "a spelling command about a word that is gone ran, or took the window down");
        window.close();
    }

    #[test]
    fn menus_say_the_commands_they_always_did() {
        let kinds: Vec<String> = super::doc::Kind::ALL.iter().map(|(_, _, id)| format!("kind:{id}")).collect();
        assert_eq!(kinds, super::KIND_COMMANDS);
        let sizes: Vec<(String, String)> = super::doc::SIZES.iter().map(|s| (format!("{s}"), format!("size:{s}"))).collect();
        assert_eq!(sizes, super::SIZE_ITEMS.map(|(l, c)| (l.to_owned(), c.to_owned())));
        let colors: Vec<String> = (0..super::COLORS.len()).map(|k| format!("color:{k}")).collect();
        assert_eq!(colors, super::COLOR_COMMANDS);
        let headings: Vec<(String, String)> = (1..=6).map(|n| (format!("Heading {n}"), format!("md:heading-{n}"))).collect();
        assert_eq!(headings, super::MD_HEADINGS.map(|(l, c)| (l.to_owned(), c.to_owned())));
    }

    /// Replace replaces as the search it's given says, in the document
    /// it's given (two documents' Replace windows, each its own search),
    /// and says whether it replaced anything: the next match, every one,
    /// none where there's no match, nothing to find, or the document is
    /// read-only (left as it was).
    #[test]
    fn replace_says_whether_it_replaced() {
        use super::{Doc, Search, replace_in};
        let search = |find: &str, with: &str, all: bool| Search { find: find.into(), replace: with.into(), wrap: true, all, ..Search::default() };
        // Two documents, two searches: each its own.
        let (mut a, mut b) = (Doc::new("one cat, two cats".into(), None), Doc::new("red fox, red hen".into(), None));
        let (sa, sb) = (search("cat", "dog", false), search("red", "blue", true));
        let (_, selected) = replace_in(&mut a, &sa, 0..0, false).unwrap();
        assert_eq!((a.text(), selected), ("one dog, two cats", 4..7));
        replace_in(&mut b, &sb, 0..0, false).unwrap();
        assert_eq!(b.text(), "blue fox, blue hen");
        // The next one from what's selected (the selection if it's one).
        replace_in(&mut a, &sa, 4..7, false).unwrap();
        assert_eq!(a.text(), "one dog, two dogs");
        // None left: nothing replaced, said so.
        assert!(replace_in(&mut a, &sa, 0..0, false).is_none());
        assert!(replace_in(&mut a, &search("cat", "dog", true), 0..0, false).is_none());
        // Nothing to find, or read-only: nothing, the text as it was.
        assert!(replace_in(&mut a, &search("", "x", false), 0..0, false).is_none());
        assert!(replace_in(&mut b, &search("fox", "cat", true), 0..0, true).is_none());
        assert_eq!((a.text(), b.text()), ("one dog, two dogs", "blue fox, blue hen"));
        // All, case-sensitive: only those that match.
        let mut c = Doc::new("Ab ab AB ab".into(), None);
        let (_, at) = replace_in(&mut c, &Search { case: true, ..search("ab", "x", true) }, 3..5, false).unwrap();
        assert_eq!((c.text(), at), ("Ab x AB x", 3..3));
    }

    #[test]
    fn guide_words() {
        let names: Vec<String> = ["Adwaita Sans", "Cantarell", "Jomolhari", "Noto Sans Arabic", "Noto Sans Bengali", "Z003"].map(String::from).to_vec();
        let chunks: Vec<&[String]> = names.chunks(2).collect();
        assert_eq!(super::guide_words(&chunks), ["Adwaita – C", "J – Noto Sans A", "Noto Sans B – Z003"]);
    }
}

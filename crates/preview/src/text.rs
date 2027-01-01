//! Text and source code: shown at once, then coloured by syntax
//! (`olo_syntax`: the one table of languages and the one highlighter that
//! StyledEdit and the palette have, so a file reads the same in each),
//! its token classes mapped onto the theme, so code reads the same in
//! light and dark mode.

use std::{
    io::Read,
    ops::Range,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub use olo_theme::Syntax as Tok;

use super::load::{Body, Send, Update, open_regular_file};

/// Read at most this much of a text file.
const MAX_BYTES: usize = 4 << 20;
const MAX_LINES: usize = 100_000;
/// Colour at most this many lines (the rest stay plain).
const MAX_HIGHLIGHT: usize = 20_000;

/// A line's coloured stretches: bytes from, to, and their token class.
pub type Spans = Vec<(u32, u32, Tok)>;

#[derive(Clone, Default)]
pub struct Text {
    pub lines: Vec<String>,
    /// Per line: byte ranges and their token class (empty until coloured;
    /// what no range covers is plain).
    pub spans: Vec<Spans>,
    pub note: String,
}

pub fn load(path: &Path, cancel: &Arc<AtomicBool>, send: Send) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    match open_regular_file(path) {
        Ok((file, _)) => load_from(path, file, cancel, send),
        Err(why) if !cancel.load(Ordering::Relaxed) => send(Update::Failed(why)),
        Err(_) => {}
    }
}

pub(crate) fn load_from(path: &Path, reader: impl Read, cancel: &Arc<AtomicBool>, send: Send) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let mut data = Vec::new();
    let read = reader.take(MAX_BYTES as u64 + 1).read_to_end(&mut data);
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    if let Err(e) = read {
        send(Update::Failed(e.to_string()));
        return;
    }
    let mut truncated = data.len() > MAX_BYTES;
    data.truncate(MAX_BYTES);
    let source = String::from_utf8_lossy(&data);
    // (One more than are shown, to know there are more: a line made for
    // each of a 4 MiB file's two million was 80 MB.)
    let mut lines = shown(&source, MAX_LINES + 1, cancel);
    if lines.len() > MAX_LINES {
        lines.truncate(MAX_LINES);
        truncated = true;
    }
    let lang = olo_syntax::detect(path, source.lines().next().unwrap_or(""));
    let kind = match lang {
        Some(l) => olo_kit_base::tr!("{} source", l.name),
        None => olo_kit_base::words::tr_keyed("Plain Text", "Plain text").into(),
    };
    let n = lines.len();
    let count = olo_kit_base::words::count(n as u64, "1 line", "{n} lines");
    let note = super::load::counted(&kind, &count);
    let note = if truncated { olo_kit_base::tr!("{} (start shown)", note) } else { note };
    let mut text = Text { lines, spans: Vec::new(), note };
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    send(Update::Body(Body::Text(text.clone())));

    let Some(lang) = lang else { return };
    let Some(spans) = colour(lang, &source, n, cancel) else { return };
    text.spans = spans;
    send(Update::Highlighted(text));
}

/// A Markdown code block's lines as they're shown and their token
/// classes, in the language its fence names ("rust", "py", "sh": no
/// classes where Olo colours no such language).
pub fn fenced(lang: &str, code: &str) -> (Vec<String>, Vec<Spans>) {
    fenced_while(lang, code, &AtomicBool::new(false))
}

pub(crate) fn fenced_while(lang: &str, code: &str, cancel: &AtomicBool) -> (Vec<String>, Vec<Spans>) {
    let lines = shown(code, usize::MAX, cancel);
    let tokens = olo_syntax::by_name(lang).and_then(|l| colour(l, code, lines.len(), cancel)).unwrap_or_default();
    (lines, tokens)
}

/// `source`'s first `most` lines as they're shown: a tab is four spaces.
fn shown(source: &str, most: usize, cancel: &AtomicBool) -> Vec<String> {
    source.lines().take(most).take_while(|_| !cancel.load(Ordering::Relaxed)).map(|l| l.replace('\t', "    ")).collect()
}

/// The token classes of `source`'s first `lines` lines (`MAX_HIGHLIGHT`
/// at most), each line's ranges counted in the line as it is shown. The
/// source is parsed as it is, tabs and all (a Makefile's mean something).
/// None if cancelled.
fn colour(lang: &'static olo_syntax::Language, source: &str, lines: usize, cancel: &AtomicBool) -> Option<Vec<Spans>> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let found = olo_syntax::colour(lang, source, lines.min(MAX_HIGHLIGHT), cancel)?;
    // (A line as it is shown has no `\r` at its end: a file from Windows.)
    source.split('\n').zip(found).map(|(line, found)| (!cancel.load(Ordering::Relaxed)).then(|| as_shown(line.strip_suffix('\r').unwrap_or(line), found))).collect()
}

/// A line's ranges moved to where they are once each tab before them is
/// four spaces.
fn as_shown(line: &str, found: Vec<(Range<usize>, Tok)>) -> Spans {
    let bytes = line.as_bytes();
    // (The ranges come in order: the tabs are counted once, along them.)
    let (mut seen, mut tabs) = (0, 0);
    let mut place = |at: usize| {
        let at = at.min(bytes.len());
        if at >= seen {
            tabs += bytes[seen..at].iter().filter(|&&b| b == b'\t').count();
            seen = at;
            at + 3 * tabs
        } else {
            at + 3 * bytes[..at].iter().filter(|&&b| b == b'\t').count()
        }
    };
    found.into_iter().map(|(r, tok)| (place(r.start) as u32, place(r.end) as u32, tok)).filter(|(a, b, _)| a < b).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Files(tempfile::TempDir);

    impl Files {
        fn new() -> Files {
            Files(tempfile::tempdir().unwrap())
        }

        /// What a preview of the file `name` holding `text` comes to:
        /// its note and each line's (class, text) once coloured.
        fn preview(&self, name: &str, text: &str) -> (String, Vec<Vec<(Tok, String)>>) {
            let p = self.0.path().join(name);
            std::fs::write(&p, text).unwrap();
            let mut got = Vec::new();
            load(&p, &Arc::new(AtomicBool::new(false)), &mut |u| got.push(u));
            let Some(Update::Highlighted(t)) = got.pop() else { panic!("{name}: not coloured") };
            let lines = t.spans.iter().zip(&t.lines).map(|(s, l)| s.iter().map(|x| (x.2, l[x.0 as usize..x.1 as usize].to_owned())).collect()).collect();
            (t.note, lines)
        }
    }

    /// The heap's allocations on each thread (`only_the_lines_shown_are_made`),
    /// as olo-voice counts its own.
    struct Counting;
    thread_local! {
        static ALLOCATIONS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
        static CANCEL: std::cell::Cell<Option<Arc<AtomicBool>>> = const { std::cell::Cell::new(None) };
    }
    fn counted() -> u64 {
        ALLOCATIONS.with(|a| a.get().0)
    }
    fn allocated() {
        let _ = ALLOCATIONS.try_with(|a| {
            let (n, stop) = a.get();
            a.set((n + 1, stop));
            if n + 1 == stop {
                let _ = CANCEL.try_with(|slot| {
                    if let Some(flag) = slot.take() {
                        flag.store(true, Ordering::Relaxed);
                    }
                });
            }
        });
    }
    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
            allocated();
            unsafe { std::alloc::System.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
            unsafe { std::alloc::System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, n: usize) -> *mut u8 {
            allocated();
            unsafe { std::alloc::System.realloc(p, l, n) }
        }
    }
    #[global_allocator]
    static COUNTING: Counting = Counting;

    /// A text with more lines than are shown makes a line only for each
    /// one shown. A 4 MiB file of short lines made two million of them,
    /// about 80 MB, to keep 100,000.
    #[test]
    fn only_the_lines_shown_are_made() {
        let source = "a\n".repeat(MAX_BYTES / 2);
        let mut shown = None;
        let before = counted();
        load_from(Path::new("short-lines.txt"), source.as_bytes(), &Arc::new(AtomicBool::new(false)), &mut |u| {
            shown.get_or_insert(u);
        });
        let made = counted() - before;
        let Some(Update::Body(Body::Text(t))) = shown else { panic!("the text wasn't shown") };
        assert_eq!((t.lines.len(), t.note.as_str()), (MAX_LINES, "Plain text, 100000 lines (start shown)"));
        // (Each line shown is made, and copied once as it's sent.)
        assert!(made < 4 * MAX_LINES as u64, "{made} allocations for {} lines shown", t.lines.len());
    }

    /// Switching files must stop work inside a single code block.
    /// Count allocations on this worker so cancellation needs no timer.
    #[test]
    fn leaving_a_markdown_preview_stops_work_inside_a_code_block() {
        let files = Files::new();
        let path = files.0.path().join("notes.md");
        let code = "fn total() -> usize { 42 }\n".repeat(4096);
        std::fs::write(&path, format!("~~~rust\n{code}~~~\n")).unwrap();
        let item = crate::Item::stat(&path).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let preview = || {
            let mut shown = None;
            let before = counted();
            crate::load::load(&item, crate::load::Want { max_image: 256 }, &cancel, &mut |update| shown = Some(update));
            (counted() - before, shown)
        };
        // Compile the language's query before counting either load.
        let _ = fenced("rust", "fn total() {}");
        let (full, shown) = preview();
        let Some(Update::Body(Body::Rich { blocks, .. })) = shown else { panic!("missing Markdown preview") };
        assert!(matches!(blocks.as_slice(), [crate::doc::Block::Code { tokens, .. }] if tokens.len() == 4096 && !tokens[0].is_empty()));

        CANCEL.with(|slot| slot.set(Some(cancel.clone())));
        ALLOCATIONS.with(|a| a.set((0, full / 2)));
        let (made, shown) = preview();
        assert!(cancel.load(Ordering::Relaxed) && shown.is_none());
        assert!(made < full * 3 / 4, "canceled preview still made {made} of {full} allocations");
    }

    #[test]
    fn colours_rust() {
        let files = Files::new();
        let (note, lines) = files.preview("a.rs", "// hi\nfn main() { let x = \"s\"; 42 }\n");
        assert_eq!(lines[0], [(Tok::Comment, "// hi".to_owned())]);
        let toks: Vec<Tok> = lines[1].iter().map(|x| x.0).collect();
        assert!(toks.contains(&Tok::Keyword) && toks.contains(&Tok::String) && toks.contains(&Tok::Number) && toks.contains(&Tok::Function), "{:?}", lines[1]);
        assert!(note.starts_with("Rust source, 2 lines"), "{note}");
    }

    /// The files asked for by name (Ben, 2026-12-02: "add syntax
    /// highlighting for .feature and .slnx and .env and .gitignore and
    /// .fs .fsproj .props .targets .nuget.cache .gitattributes"): each
    /// previews as what it is, with something of it coloured.
    #[test]
    fn the_files_asked_for_are_coloured() {
        let files = Files::new();
        let has = |lines: &[Vec<(Tok, String)>], tok: Tok, text: &str| lines.iter().flatten().any(|(t, s)| *t == tok && s == text);
        for (name, text, kind, tok, coloured) in [
            ("calendar.ply", "app Calendar { state day = 1 }", "Ply", Tok::Keyword, "app"),
            ("entry.otalk", "action advance() { day += 1 }", "otalk", Tok::Keyword, "action"),
            ("calendar.crum", "fn next(day: int) -> int => day + 1", "Crumpet", Tok::Function, "next"),
            ("login.feature", "Feature: Login\n  Scenario: Ok\n    Given a user\n", "Gherkin", Tok::Keyword, "Feature:"),
            // (As Visual Studio writes it: its lines end `\r\n`.)
            ("Olo.slnx", "<Solution>\r\n  <Project Path=\"a.fsproj\" />\r\n</Solution>\r\n", "XML", Tok::Tag, "Project"),
            (".env", "# local\nDB_HOST=localhost\n", "Environment", Tok::Attribute, "DB_HOST"),
            (".gitignore", "# build\n/target/\n*.log\n", "Git Ignore", Tok::Comment, "# build"),
            ("Program.fs", "module Program\nlet main argv = 0\n", "F#", Tok::Keyword, "let"),
            ("Olo.fsproj", "<Project Sdk=\"Microsoft.NET.Sdk\">\n</Project>\n", "XML", Tok::Attribute, "Sdk"),
            ("Directory.Build.props", "<Project>\n  <PropertyGroup />\n</Project>\n", "XML", Tok::Tag, "PropertyGroup"),
            ("Directory.Build.targets", "<Project>\n  <Target Name=\"a\" />\n</Project>\n", "XML", Tok::Tag, "Target"),
            ("project.nuget.cache", "{\n  \"version\": 2,\n  \"success\": true\n}\n", "JSON", Tok::Attribute, "\"version\""),
            (".gitattributes", "* text=auto\n*.png binary\n", "Git Attributes", Tok::Attribute, "binary"),
        ] {
            let (note, lines) = files.preview(name, text);
            assert!(note.starts_with(&format!("{kind} source")), "{name}: {note}");
            assert!(has(&lines, tok, coloured), "{name}: {coloured:?} isn't {tok:?} in {lines:?}");
        }
    }

    /// A line's colours are on the characters they belong to where its
    /// tabs are shown as spaces.
    #[test]
    fn colours_follow_tabs_shown_as_spaces() {
        let files = Files::new();
        let (_, lines) = files.preview("main.go", "package main\nfunc main() {\n\tx := \"a\"\t// c\n}\n");
        assert_eq!(lines[2], [(Tok::String, "\"a\"".to_owned()), (Tok::Comment, "// c".to_owned())]);
    }

    /// A Markdown code block: coloured by its fence's word, shown plain
    /// where the word names nothing Olo colours.
    #[test]
    fn a_fenced_block_is_coloured_by_its_word() {
        for name in ["ply", "ply3", "otalk", "crum", "Crumpet"] {
            let (_, tokens) = fenced(name, "\t// café");
            assert_eq!(tokens, [vec![(4, 12, Tok::Comment)]], "{name}");
        }
        let (lines, tokens) = fenced("py", "def f():\n\treturn 1");
        assert_eq!(lines, ["def f():", "    return 1"]);
        assert_eq!(tokens[0][0], (0, 3, Tok::Keyword));
        assert!(tokens[1].contains(&(4, 10, Tok::Keyword)) && tokens[1].contains(&(11, 12, Tok::Number)), "{tokens:?}");
        let (lines, tokens) = fenced("klingon", "a\nb");
        assert_eq!((lines.len(), tokens.len()), (2, 0));
    }
}

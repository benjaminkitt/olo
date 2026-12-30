//! Log Viewer: every Olo program's log in one place, from the user's
//! journal (read natively, journal.rs, on a worker thread, reader.rs),
//! live as it is written. One search (the kit's query language: words,
//! "phrases", -words, and `program:` several or `all`, `-program:`,
//! `level:`, `since:`, `pid:`) with the filters as menus beside it; a
//! line's full text below the list, and Show in Context for the lines
//! around one. On Olo's own kit (olo-kit): one view on its window's
//! looper, told each batch of lines by the reader's thread.
//!
//! For agents the same query prints from the command line:
//! `olo-logs --print [--query TEXT] [--since 10m|2h|today|boot|all]
//! [--level info|warning|error] [--program NAME | --all-programs]
//! [--find TEXT] [--json] [--follow]`.

mod highlight;
mod journal;
mod model;
mod reader;

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use model::{Level, Line, Now, Query, Since};
use olo_kit::{
    Child, ClickEvent, ClipboardItem, Cx, Element, Font, FontWeight, Hsla, IntoElement as _, Menu, MenuBar, ParentElement as _, Pixels, Point, SharedString, Styled as _, TextRun, View, WindowHandle,
    WindowOptions, agent, canvas, clipboard, div,
    file_panel::{self, FilePanel, PanelResult},
    instance::{self, Launch},
    menu, metrics as m, px,
    search::{self, Facet, SearchEvent, SearchField, search_field},
    style::{self, c},
    theme,
    widgets::{Button, CheckBox, Column, ColumnListView, ListModel, TextView, text_view},
};
use olo_kit_base::list::ListState;
use olo_theme::Palette;
use reader::Update;
use serde::{Deserialize, Serialize};

const APP_ID: &str = "olo.logs";
const TITLE: &str = "Log Viewer";

const LEVELS: [(Level, &str); 4] = [(Level::Debug, "Everything"), (Level::Info, "Info and Above"), (Level::Warning, "Warnings and Errors"), (Level::Error, "Errors Only")];
const LEVEL_CODES: [&str; 4] = ["debug", "info", "warning", "error"];
const TIMES: [(Since, &str); 5] = [(Since::Minutes(10), "Last 10 Minutes"), (Since::Minutes(60), "Last Hour"), (Since::Today, "Today"), (Since::Boot, "Since Startup"), (Since::All, "Everything")];

/// The height of the pane under the list with the selected line in full.
const DETAIL: f32 = 112.0;
/// That pane shows in a window at least this tall; in a shorter one (a
/// quarter of a screen, a half or a third of its height) it gives way and
/// the list has the room: it showed one row in a quarter, none in a third
/// (CLAUDE.md, "Every tiling layout"). The line is still the list's, and
/// Show in Context's.
const DETAIL_ROOM: f32 = 480.0;
/// The window's least: a third of the smallest screen, either way, as
/// tiling has it beside Deskbar (349 points of content across).
const MIN_WIDTH: f32 = 346.0;
const MIN_HEIGHT: f32 = 220.0;
/// The least the Message column is given (the last: it fills the rest).
const MESSAGE_LEAST: f32 = 200.0;

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    /// The search's text: its filters stay from one run to the next.
    search: String,
    live: bool,
    /// From before the search was one text: read once, then `search`.
    #[serde(skip_serializing)]
    query: Option<OldQuery>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { search: String::new(), live: true, query: None }
    }
}

/// The filters as they were kept before (a menu each).
#[derive(Deserialize, Default)]
#[serde(default)]
struct OldQuery {
    since: Option<Since>,
    level: Option<Level>,
    program: Option<String>,
    all_programs: bool,
}

impl OldQuery {
    fn text(&self) -> String {
        let mut t = String::new();
        let mut set = |key: &str, values: &[&str]| search::set_filter(&mut t, model::KEYS, key, values);
        if let Some(p) = &self.program {
            set("program", &[p]);
        } else if self.all_programs {
            set("program", &["all"]);
        }
        if let Some(l) = self.level.filter(|&l| l != Level::Info) {
            set("level", &[LEVEL_CODES[LEVELS.iter().position(|(x, _)| *x == l).unwrap_or(1)]]);
        }
        if let Some(s) = self.since.filter(|&s| s != Since::Boot) {
            set("since", &[&s.code()]);
        }
        t
    }
}

fn settings_path() -> std::path::PathBuf {
    olo_xdg::config_dir().join("logs.json")
}

/// The window on reload. A fresh launch still starts from the saved filters.
#[derive(Serialize, Deserialize)]
struct Saved {
    source: Option<std::ffi::OsString>,
    search: String,
    live: bool,
    before_context: Option<String>,
    place: Place,
}

/// Use source line numbers so a time filter can drop rows while Logs
/// restarts. A continuous selection takes one range, even for Select All.
#[derive(Clone, Serialize, Deserialize)]
struct Place {
    selected: Vec<Range<usize>>,
    anchor: Option<usize>,
    cursor: Option<usize>,
    roving: bool,
    top: Option<usize>,
    offset: (f32, f32),
    following: bool,
}

struct Logs {
    settings: Settings,
    lines: Vec<Line>,
    /// The lines shown (indices into `lines`).
    view: Vec<usize>,
    warnings: usize,
    errors: usize,
    /// The query the search's text asks for.
    query: Query,
    /// The programs in the query's time, and how many lines each has
    /// there.
    programs: BTreeMap<Arc<str>, usize>,
    /// The time `programs` are of (words and the level don't change them;
    /// Today's with its midnight, [`programs_key`]), set when a filter that
    /// counted them is done and cleared when another time is asked for:
    /// one replaced before then leaves the counting to the next, and a
    /// batch read meanwhile, counted by that other time's test, leaves
    /// them untrusted.
    programs_since: Option<(Since, u64)>,
    /// The search's filters (their values and counts), made again when
    /// the programs change, and in another language.
    facets: Option<(&'static str, Rc<Vec<Facet>>)>,
    /// Lines being chosen again, a slice at a time (`refilter`); the
    /// count tells a slice asked for by an earlier filter from this one's.
    filter: Option<Filter>,
    filters: u64,
    /// How long a slice of filtering goes on for ([`FILTER_SLICE`]; a
    /// test's zero makes each slice one step).
    slice: Duration,
    /// Selections let go of, dropped a slice at a time
    /// ([`Logs::filter_on`]): one of a whole log took its own frame.
    spent: Vec<BTreeSet<usize>>,
    /// For each process, the line of its own that last grew under the
    /// query (and a filter under way, made of it), the only one of its
    /// lines that still can, and which of the words that line has, so
    /// that more text for it is looked through alone; None where it has
    /// one the query leaves out. Up to 4097 processes.
    words_met: std::collections::HashMap<u32, (usize, Option<Vec<bool>>)>,
    /// A sliding window of time ("Last 10 Minutes") moving on: the count
    /// of the tick that's waited for.
    ticks: u64,
    ticking: bool,
    /// The end of the day a timer waits for ([`Msg::Midnight`]): one a
    /// day, however often the search changes.
    midnight_due: Option<u64>,
    /// Goes up as the selection changes (the list's, at once; Select All),
    /// so a filter carrying it over knows it's the one it began with
    /// ([`Merge`]).
    sel_gen: Rc<std::cell::Cell<u64>>,
    now: Now,
    /// The search from before Show in Context, to go back to.
    before_context: Option<String>,
    list: ListModel,
    search: Child<SearchField>,
    detail: Child<TextView>,
    detail_clock: (&'static str, bool),
    /// The pane under the list is hidden (the window too short for it)
    /// and not made for the line selected now: made when it shows, not
    /// each time the line grows.
    detail_stale: bool,
    /// The selected line (an index into `lines`).
    selected: Option<usize>,
    /// Whether the list showed its last row (live lines keep it there).
    at_end: bool,
    loaded: bool,
    failed: Option<String>,
    /// What the lines are of: the journal, or a log file an app writes
    /// beside it (an Agent Screen's).
    source: Option<PathBuf>,
    /// Reapply the selection as the reader delivers each batch, then
    /// restore the scroll position once the list has all its rows.
    restoring: Option<Place>,
    /// Bumped when the source changes: the reader of the one before stops,
    /// and what it sent is dropped.
    generation: Arc<AtomicU64>,
    /// File ▸ Open Log File's panel, while it's open.
    panel: Option<WindowHandle<file_panel::PanelView>>,
    /// The Agent Screens' logs, as last looked for (File ▸ Agent Screen
    /// Logs), and when.
    screen_logs: (Option<Instant>, Vec<ScreenLog>),
    screen_logs_pending: bool,
    /// Each message's highlighting as its row shows it, by its line (an
    /// index into `lines`) and the message's length (a message only
    /// grows, by lines that continue it, so the two say what it holds):
    /// worked out once, not again for every frame a row is painted (a
    /// live resize paints every row it shows each step: a tenth of its
    /// work was this). Let go of when it holds more than `SPANS_KEPT`,
    /// and with the lines.
    spans: std::cell::RefCell<std::collections::HashMap<(usize, usize), Rc<[(Range<usize>, highlight::Kind)]>>>,
}

/// The most messages' highlighting `Logs::spans` keeps (a few screens'
/// worth: a list shows its rows, not its lines).
const SPANS_KEPT: usize = 4096;

/// What the window is told.
enum Msg {
    /// An update from the reader of source `generation` ([`Logs::start`]).
    Read(u64, Update),
    /// The next slice of filter number this.
    FilterOn(u64),
    /// Tick number this: time moved on.
    Tick(u64),
    /// The day that ends at this (`Now::day_end`) may have ended: its
    /// timer, or a line read from past it.
    Midnight(u64),
    /// The search's text changed.
    Searched,
    /// The list's selection changed.
    Selected,
    Context(usize, Point<Pixels>),
    Command(String),
    /// The Open Log File panel's answer.
    Opened(Option<PathBuf>),
    /// Launched again: the search to show and the log to read.
    Launch(Option<String>, Option<PathBuf>),
    ScreenLogs(Vec<ScreenLog>),
}

/// Log Viewer's commands: its menus', its list's context menu's and its
/// buttons'. Anything else isn't one, and `View::command` says so: an
/// agent's `invoke` of a command it hasn't, or of a menu's label
/// ("Live"), was taken and nothing done, said done (QA, 2026-11-28),
/// where a label is looked up and an unknown command refused.
#[derive(Debug, PartialEq)]
enum Command {
    Copy,
    SelectAll,
    Find,
    Live,
    Context,
    Back,
    OnlyProgram,
    End,
    Journal,
    OpenFile,
    Close,
    Quit,
    /// A log to read, named by `file-hex:` or the older `file:` command.
    File(PathBuf),
}

impl Command {
    fn parse(command: &str) -> Option<Command> {
        Some(match command {
            "copy" => Command::Copy,
            "select-all" => Command::SelectAll,
            "find" => Command::Find,
            "live" => Command::Live,
            "context" => Command::Context,
            "back" => Command::Back,
            "only-program" => Command::OnlyProgram,
            "end" => Command::End,
            "journal" => Command::Journal,
            "open-file" => Command::OpenFile,
            "close" => Command::Close,
            "quit" => Command::Quit,
            c if c.starts_with("file-hex:") => Command::File(decode_log_path(c.strip_prefix("file-hex:")?)?),
            c => Command::File(PathBuf::from(c.strip_prefix("file:").filter(|p| !p.is_empty())?)),
        })
    }
}

fn log_file_command(path: &std::path::Path) -> String {
    use std::fmt::Write as _;
    let mut command = String::from("file-hex:");
    for byte in path.as_os_str().as_encoded_bytes() {
        write!(&mut command, "{byte:02x}").unwrap();
    }
    command
}

fn decode_log_path(hex: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    if pairs.is_empty() || !remainder.is_empty() {
        return None;
    }
    let digit = |byte: u8| (byte as char).to_digit(16).map(|n| n as u8);
    let bytes = pairs.iter().map(|&[high, low]| Some(digit(high)? * 16 + digit(low)?)).collect::<Option<Vec<u8>>>()?;
    (!bytes.contains(&0)).then(|| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

fn display_relative_log_path(path: &std::path::Path) -> String {
    use std::fmt::Write as _;
    let mut shown = String::new();
    for chunk in path.as_os_str().as_encoded_bytes().utf8_chunks() {
        shown.push_str(&chunk.valid().replace('\\', "\\\\").replace('\r', "\\r").replace('\n', "\\n"));
        for byte in chunk.invalid() {
            write!(&mut shown, "\\x{byte:02X}").unwrap();
        }
    }
    shown
}

#[derive(Debug, PartialEq, Eq)]
struct ScreenLog {
    name: String,
    recorder: bool,
    path: PathBuf,
    relative: PathBuf,
}

fn screen_log_labels(logs: &[ScreenLog]) -> Vec<(String, &PathBuf)> {
    let mut labels = Vec::with_capacity(logs.len());
    let mut counts = BTreeMap::new();
    for log in logs {
        let label = if log.recorder { olo_kit::tr!("{} · Recorder", log.name) } else { log.name.clone() };
        *counts.entry(label.clone()).or_insert(0usize) += 1;
        labels.push(label);
    }
    labels
        .into_iter()
        .zip(logs)
        .map(|(mut label, log)| {
            if counts[&label] > 1 {
                let relative = display_relative_log_path(&log.relative);
                label.push_str(&format!(" ({relative})"));
                // A file's own name can already include this suffix.
                // Keep those names and number only the conflicting labels.
                if counts.contains_key(&label) {
                    let base = label;
                    let mut number = 2;
                    loop {
                        label = format!("{base} · {number}");
                        if !counts.contains_key(&label) {
                            break;
                        }
                        number += 1;
                    }
                }
                counts.insert(label.clone(), 1);
            }
            (label, &log.path)
        })
        .collect()
}

fn screen_logs_menu(logs: &[ScreenLog], source: Option<&std::path::Path>) -> Menu {
    let mut menu = Menu::new("Agent Screen Logs");
    for (name, path) in screen_log_labels(logs) {
        menu = menu.item(name, log_file_command(path)).checked(source == Some(path.as_path()));
    }
    if logs.is_empty() {
        menu = menu.item("No Agent Screens", "").enabled(false);
    }
    menu
}

/// The Agent Screens' startup, recorder, and program logs, newest first.
fn screen_logs() -> Vec<ScreenLog> {
    #[cfg(test)]
    tests::hold_log_scan();
    let dir = olo_xdg::screens_runtime_dir(&olo_xdg::runtime_dir());
    screen_logs_in(&dir)
}

fn screen_logs_in(dir: &std::path::Path) -> Vec<ScreenLog> {
    use std::{
        fs::{File, OpenOptions},
        os::{fd::AsRawFd as _, unix::fs::OpenOptionsExt as _},
        path::Path,
    };

    // Read children through the opened directory so a replaced path does
    // not send the menu through a symlink.
    let open_dir = |path: &Path| {
        let fd = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).ok()?;
        let cursor = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
        Some((fd, cursor))
    };
    let read_logs = |fd: &File, display: &Path| {
        let cursor = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
        std::fs::read_dir(cursor)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = PathBuf::from(entry.file_name());
                let metadata = entry.metadata().ok()?;
                if !metadata.is_file() || name.extension().is_none_or(|ext| ext != "log") {
                    return None;
                }
                let path = display.join(&name);
                let relative = path.strip_prefix(dir).ok()?.to_owned();
                Some((metadata.modified().ok()?, ScreenLog { name: olo_kit::files::display_basename(name.file_stem()?), recorder: false, path, relative }))
            })
            .collect::<Vec<_>>()
    };
    let Some((runtime, runtime_cursor)) = open_dir(dir) else { return Vec::new() };
    let mut entries = read_logs(&runtime, dir);
    let logs_dir = dir.join("logs");
    if let Some((logs, logs_cursor)) = open_dir(&runtime_cursor.join("logs")) {
        entries.extend(read_logs(&logs, &logs_dir));
        if let Some((recorders, _)) = open_dir(&logs_cursor.join("recorders")) {
            entries.extend(read_logs(&recorders, &logs_dir.join("recorders")).into_iter().map(|(at, mut log)| {
                log.recorder = true;
                (at, log)
            }));
        }
        if let Some((_programs, programs_cursor)) = open_dir(&logs_cursor.join("programs"))
            && let Ok(screens) = std::fs::read_dir(programs_cursor)
        {
            for screen in screens.flatten() {
                let Some((programs, _)) = open_dir(&screen.path()) else { continue };
                let name = screen.file_name();
                let display = logs_dir.join("programs").join(&name);
                let name = olo_kit::files::display_basename(&name);
                entries.extend(read_logs(&programs, &display).into_iter().map(|(at, mut log)| {
                    log.name = format!("{name} · {}", log.name);
                    (at, log)
                }));
            }
        }
    }
    entries.sort_by_key(|item| std::cmp::Reverse(item.0));
    entries.into_iter().take(24).map(|(_, log)| log).collect()
}

/// The lines being chosen again for a new query (`Logs::refilter`), a
/// slice of them at a time: a day's journal is hundreds of thousands of
/// lines, and a keystroke in the search must not hold a frame up. The
/// lines shown change once it has been through them all.
struct Filter {
    query: Query,
    now: Now,
    /// The next line to look at.
    next: usize,
    view: Vec<usize>,
    warnings: usize,
    errors: usize,
    /// The programs in the query's time, when they are found again.
    programs: Option<BTreeMap<Arc<str>, usize>>,
    /// The line to select and show when done (Show in Context), else
    /// the selected one stays selected if it's still there.
    select: Option<usize>,
    /// The selection carried over to `view`'s rows, without `select`.
    merge: Option<Merge>,
}

/// The selection carried over from the rows shown to a filter's once
/// its lines are gone through, a slice at a time ([`Logs::filter_on`]),
/// so a large one takes no frame of its own (all of a log selected was
/// copied, searched for and made again at the end, every five seconds
/// of Last 10 Minutes). Begun again when the selection changes
/// ([`Logs::sel_gen`]), or a row moves before what it has carried over
/// (`stale`); rows that come or go after that leave it as it was, so a
/// log written to all the time doesn't keep it from ending.
struct Merge {
    /// `sel_gen` when it began.
    began: u64,
    /// A row moved before those carried over (among those shown, before
    /// `next`; among the filter's, before `from`), or a line looked for
    /// came into the filter's rows ([`Logs::judge_again`]).
    stale: bool,
    /// The last line looked for, found or not.
    checked: Option<usize>,
    /// The next row selected to carry over.
    next: usize,
    /// The filter's row past the last one found.
    from: usize,
    /// The filter's rows of the lines selected, so far.
    rows: Vec<usize>,
    /// Every row so far kept, at the number it had: if all are, the
    /// selection stays as it is.
    same: bool,
    /// `rows` as the list keeps them, where they aren't `same`.
    set: BTreeSet<usize>,
}

impl Merge {
    fn new(began: u64) -> Merge {
        Merge { began, stale: false, checked: None, next: 0, from: 0, rows: Vec::new(), same: true, set: BTreeSet::new() }
    }
}

/// What `programs` counted ([`Logs::programs_since`]): the time, and for
/// Today the midnight it began at (counts made before midnight are
/// yesterday's).
fn programs_key(since: Since, now: &Now) -> (Since, u64) {
    (since, if since == Since::Today { now.midnight } else { 0 })
}

/// How long a slice of filtering goes on for before frames get their
/// turn (`Filter`).
const FILTER_SLICE: Duration = Duration::from_millis(2);

/// `[u8; 4]` of a colour, for mixing.
fn rgba(h: Hsla) -> [u8; 4] {
    let r = olo_kit::Rgba::from(h);
    [(r.r * 255.0).round() as u8, (r.g * 255.0).round() as u8, (r.b * 255.0).round() as u8, (r.a * 255.0).round() as u8]
}

/// `text` highlighted in the palette's colours (highlight.rs), on `base`,
/// what `query`'s words find marked.
fn highlighted(text: &str, timestamp_len: usize, font: &Font, base: Hsla, p: &Palette, query: &search::Query) -> Vec<TextRun> {
    highlighted_as(text, &highlight::after_timestamp(text, timestamp_len), font, base, p, query)
}

/// [`highlighted`] with `text`'s highlighting worked out already.
fn highlighted_as(text: &str, kinds: &[(Range<usize>, highlight::Kind)], font: &Font, base: Hsla, p: &Palette, query: &search::Query) -> Vec<TextRun> {
    use highlight::Kind;
    use olo_theme::mix;
    let bg = p.document_background;
    let text_rgba = rgba(base);
    let color = |k: Kind| match k {
        Kind::Plain => base,
        Kind::Target => c(mix(text_rgba, bg, 0.45)),
        Kind::Punct => c(mix(text_rgba, bg, 0.3)),
        Kind::Key => c(p.keyboard_navigation),
        Kind::Str => c(p.success),
        Kind::Number => c(mix(p.failure, p.keyboard_navigation, 0.5)),
        Kind::Path => c(mix(p.success, p.keyboard_navigation, 0.5)),
        Kind::Type => c(olo_theme::readable(mix(p.failure, p.tab_focused, 0.5), bg, 4.5)),
        Kind::Bad => c(p.failure),
    };
    let spans: Vec<(Range<usize>, Hsla)> = kinds.iter().map(|(r, k)| (r.clone(), color(*k))).collect();
    search::runs(text, font, base, &spans, &search::found(text, query), search::mark_color(p))
}

/// A line's message as its row shows it: its first line, and an
/// ellipsis if there is more.
/// A line's Message cell: its first line, "…" after it when there's
/// more. (Made shared at once: copied once, not into a `String` and then
/// again.)
fn message_text(l: &Line) -> SharedString {
    let first = l.first_line();
    if l.message.len() > first.len() { format!("{first} …").into() } else { SharedString::new(first) }
}

fn clock_key() -> (&'static str, bool) {
    (olo_kit::words::current().code, olo_kit::clock::twenty_four_hour())
}

fn level_label() -> &'static str {
    olo_kit::words::tr_keyed("Log Level", "Level")
}

/// Line `line` (of level `level`) into the rows `view` (in order) or out
/// of them, as `shown` says, with the warnings and errors they count;
/// the row it came in at or went from, if it moved.
fn place(view: &mut Vec<usize>, (warnings, errors): (&mut usize, &mut usize), line: usize, level: Level, shown: bool) -> Option<usize> {
    let counted = match level {
        Level::Warning => Some(warnings),
        Level::Error => Some(errors),
        _ => None,
    };
    match (view.binary_search(&line), shown) {
        (Err(at), true) => {
            view.insert(at, line);
            if let Some(n) = counted {
                *n += 1;
            }
            Some(at)
        }
        (Ok(at), false) => {
            view.remove(at);
            if let Some(n) = counted {
                *n = n.saturating_sub(1);
            }
            Some(at)
        }
        _ => None,
    }
}

/// Whether line `i`, `l`, grown from `before` bytes, has all of
/// `query`'s words: looked through whole the first time it grows under
/// `query`, then only as far as the text that came since, with which of
/// them it has kept in `met`, under its process. One with a word the
/// query leaves out isn't looked through again. A process's lines grow
/// one after another ([`model::Builder`] joins more text to its last
/// line, a log file's reader to its last), so one kept for an earlier
/// line goes; past 4096 processes, as in the builder, all go, and a
/// line that grows again is looked through whole once more.
fn words_hold(query: &Query, met: &mut std::collections::HashMap<u32, (usize, Option<Vec<bool>>)>, i: usize, l: &Line, before: usize) -> bool {
    if query.words.terms.is_empty() {
        return true;
    }
    if let Some((line, kept)) = met.get_mut(&l.pid)
        && *line == i
    {
        let Some(m) = kept else { return false };
        return match query.more_words(m, &l.message[..before], &l.message[before + 1..]) {
            Some(all) => all,
            None => {
                *kept = None;
                false
            }
        };
    }
    if met.len() > 4096 && !met.contains_key(&l.pid) {
        met.clear();
    }
    let m = query.words_of(l);
    let all = m.as_ref().is_some_and(|m| m.iter().all(|w| *w));
    met.insert(l.pid, (i, m));
    all
}

fn line_text(l: &Line, when: String) -> String {
    let pid = if l.pid != 0 { format!("[{}]", l.pid) } else { String::new() };
    format!("{when} {}{pid} {}: {}", l.program, l.level.name(), l.message)
}

impl Logs {
    fn new(settings: Settings, source: Option<PathBuf>, cx: &mut Cx<Self>) -> Logs {
        let query = Query::from_text(&settings.search);
        let search = search_field(cx, "Search: words, program:, level:, since:");
        let text = settings.search.clone();
        search.update(cx, |s, cx| s.set_text(text, cx));
        cx.subscribe(&search, |_: &mut Logs, e: &SearchEvent, cx| {
            if let SearchEvent::Changed = e {
                cx.send(Msg::Searched);
            }
        });
        let detail = text_view(cx, |v| v.mono(true).empty_text("Select a line to read it whole."));
        let mut logs = Logs {
            settings,
            lines: Vec::new(),
            view: Vec::new(),
            warnings: 0,
            errors: 0,
            query,
            programs: BTreeMap::new(),
            programs_since: None,
            facets: None,
            filter: None,
            filters: 0,
            slice: FILTER_SLICE,
            spent: Vec::new(),
            words_met: std::collections::HashMap::new(),
            ticks: 0,
            ticking: false,
            midnight_due: None,
            sel_gen: Rc::default(),
            now: Now::get(),
            before_context: None,
            list: ListModel::new(true),
            search,
            detail,
            detail_clock: clock_key(),
            detail_stale: false,
            selected: None,
            at_end: true,
            loaded: false,
            failed: None,
            source,
            restoring: None,
            generation: Arc::new(AtomicU64::new(0)),
            panel: None,
            screen_logs: (None, Vec::new()),
            screen_logs_pending: false,
            spans: Default::default(),
        };
        logs.start(cx);
        logs.tick(cx);
        logs
    }

    fn store(&self) {
        olo_kit::store::save(settings_path(), &self.settings);
    }

    fn title(&self) -> String {
        title_of(self.source.as_deref())
    }

    /// Read the source from the start, on a worker (the one before's
    /// reader stopping).
    fn start(&mut self, cx: &mut Cx<Self>) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.restoring = None;
        self.lines.clear();
        // (Their messages' highlighting goes with them: kept by the
        // line's index, which a new source's lines take again.)
        self.spans.borrow_mut().clear();
        self.view.clear();
        (self.warnings, self.errors) = (0, 0);
        self.programs.clear();
        self.programs_since = None;
        self.facets = None;
        self.filter = None;
        self.words_met.clear();
        self.before_context = None;
        *self.list.state_mut() = ListState { multiple: true, ..ListState::default() };
        self.selected = None;
        self.at_end = true;
        self.loaded = false;
        self.failed = None;
        self.show_detail(cx);
        let (to, current, source) = (cx.messenger(), self.generation.clone(), self.source.clone());
        std::thread::Builder::new()
            .name("journal".into())
            .spawn(move || {
                let mut on = |u: Update| {
                    if current.load(Ordering::SeqCst) != generation {
                        return false;
                    }
                    // Nothing new: nothing to send.
                    if !matches!(&u, Update::Lines { new, more } if new.is_empty() && more.is_empty()) {
                        return to.send(Msg::Read(generation, u));
                    }
                    true
                };
                match &source {
                    Some(path) => reader::run_file(path, true, reader::Wake::default(), &mut on),
                    None => reader::run(true, None, reader::Wake::default(), &mut on),
                }
            })
            .expect("thread");
        cx.set_window_title(self.title());
        cx.invalidate();
    }

    /// Read `source` (None: the journal) instead.
    fn read(&mut self, source: Option<PathBuf>, cx: &mut Cx<Self>) {
        if source != self.source {
            self.source = source;
            self.start(cx);
        }
    }

    fn count(&mut self, i: usize) {
        match self.lines[i].level {
            Level::Warning => self.warnings += 1,
            Level::Error => self.errors += 1,
            _ => {}
        }
    }

    /// Choose the lines shown again (the query changed, or time moved
    /// on), a slice at a time from now (`Filter`); then select line
    /// `select`.
    fn refilter(&mut self, select: Option<usize>, cx: &mut Cx<Self>) {
        self.now = Now::get();
        let since = self.query.since;
        if self.programs_since != Some(programs_key(since, &self.now)) {
            self.programs_since = None;
        }
        let programs = (self.programs_since.is_none() || matches!(since, Since::Minutes(_) | Since::Seconds(_))).then(BTreeMap::new);
        let merge = select.is_none().then(|| Merge::new(self.sel_gen.get()));
        // (What one under way built goes with the rest let go of.)
        if let Some(Filter { merge: Some(m), .. }) = self.filter.take()
            && !m.set.is_empty()
        {
            self.spent.push(m.set);
        }
        self.filter = Some(Filter { query: self.query.clone(), now: self.now, next: 0, view: Vec::new(), warnings: 0, errors: 0, programs, select, merge });
        self.words_met.clear();
        // A slice, then frames' turn, until done.
        self.filters += 1;
        cx.send(Msg::FilterOn(self.filters));
        self.tick(cx);
        cx.invalidate();
    }

    /// A sliding window of time ("Last 10 Minutes") is chosen again every
    /// five seconds while it's asked for, and Today when the day ends
    /// (nothing ticks otherwise; Today stayed yesterday's overnight).
    fn tick(&mut self, cx: &mut Cx<Self>) {
        self.ticks += 1;
        self.ticking = matches!(self.query.since, Since::Minutes(_) | Since::Seconds(_));
        if self.ticking {
            cx.after(Duration::from_secs(5), Msg::Tick(self.ticks));
        }
        // (One timer for the day's end, kept when the search changes and
        // when Today is left, which it's passed over for then: each change
        // made another, held by the looper until midnight.)
        if self.query.since == Since::Today && self.midnight_due != Some(self.now.day_end) {
            self.midnight_due = Some(self.now.day_end);
            cx.after(Duration::from_micros(self.now.day_end.saturating_sub(Now::get().time)), Msg::Midnight(self.now.day_end));
        }
    }

    /// Today has ended (by the clock now, not only by the tick, which the
    /// clock set back brings early): the lines of the new day chosen, and
    /// the programs counted again. (Asked for at the tick, and by a line
    /// read from past the day's end, as after the computer slept through
    /// midnight: the looper's timers wait while it sleeps.)
    fn day_ended(&mut self, cx: &mut Cx<Self>) {
        if Now::get().midnight == self.now.midnight {
            self.tick(cx);
            return;
        }
        let select = self.filter.as_ref().and_then(|f| f.select);
        self.refilter(select, cx);
    }

    /// Go on with the filter under way for a slice, and drop some of the
    /// selections let go of ([`Self::spent`]); whether both are done.
    fn filter_on(&mut self, cx: &mut Cx<Self>) -> bool {
        let (start, slice) = (Instant::now(), self.slice);
        self.let_go_of_some();
        let Some(f) = self.filter.as_mut() else { return self.let_go_of_rest(start) };
        while f.next < self.lines.len() {
            let end = (f.next + 4096).min(self.lines.len());
            for (i, l) in self.lines[f.next..end].iter().enumerate() {
                if let Some(programs) = &mut f.programs
                    && f.query.in_time(l, &f.now)
                {
                    match programs.get_mut(&l.program) {
                        Some(n) => *n += 1,
                        None => {
                            programs.insert(l.program.clone(), 1);
                        }
                    }
                }
                if f.query.matches(l, &f.now) {
                    f.view.push(f.next + i);
                    match l.level {
                        Level::Warning => f.warnings += 1,
                        Level::Error => f.errors += 1,
                        _ => {}
                    }
                }
            }
            f.next = end;
            if start.elapsed() >= slice {
                return false;
            }
        }
        // The selection carried over, once every line is gone through:
        // its rows, then the set the list keeps of them, where they moved.
        // (Lines read meanwhile are only added at the end of both views,
        // which the walk takes first, so the rows found stay right.)
        if let Some(m) = &mut f.merge {
            if m.stale || m.began != self.sel_gen.get() {
                if !m.set.is_empty() {
                    self.spent.push(std::mem::take(&mut m.set));
                }
                *m = Merge::new(self.sel_gen.get());
            }
            let state = self.list.state();
            for (n, &s) in state.selected.range(m.next..).enumerate() {
                m.next = s + 1;
                let line = self.view.get(s).copied();
                m.checked = line.or(m.checked);
                // (Both in the lines' order: each is found past the last.)
                match line.map(|l| f.view[m.from..].binary_search(&l)) {
                    Some(Ok(at)) => {
                        let r = m.from + at;
                        m.rows.push(r);
                        (m.same, m.from) = (m.same && r == s, r + 1);
                    }
                    _ => m.same = false,
                }
                if n % 1024 == 1023 && start.elapsed() >= slice {
                    return false;
                }
            }
            while !m.same && m.set.len() < m.rows.len() {
                let put = m.set.len();
                m.set.extend(&m.rows[put..(put + 1024).min(m.rows.len())]);
                if start.elapsed() >= slice {
                    return false;
                }
            }
        }
        let mut f = self.filter.take().expect("a filter");
        // The rows were of the lines shown before: the lines selected
        // (the one Show in Context asked for, else all of them) keep
        // their rows where they're still shown, the anchor and cursor
        // too (selected or not), else the first. (A refilter kept only the
        // first selected, and an anchor or cursor only on a row selected.)
        let line = |r: usize| self.view.get(r).copied();
        let (anchor, cursor) = match f.select {
            Some(l) => (Some(l), Some(l)),
            None => {
                let state = self.list.state();
                (state.anchor.and_then(line), state.cursor.and_then(line))
            }
        };
        // (None: as they were.)
        let rows: Option<BTreeSet<usize>> = match (f.select, f.merge.take()) {
            (Some(l), _) => Some(f.view.binary_search(&l).ok().into_iter().collect()),
            (None, m) => m.filter(|m| !m.same).map(|m| m.set),
        };
        (self.view, self.warnings, self.errors) = (f.view, f.warnings, f.errors);
        if let Some(programs) = f.programs {
            self.programs = programs;
            self.programs_since = Some(programs_key(f.query.since, &f.now));
            self.facets = None;
        }
        let row = {
            let mut state = self.list.state_mut();
            if let Some(rows) = rows {
                let old = std::mem::replace(&mut state.selected, rows);
                if !old.is_empty() {
                    self.spent.push(old);
                }
            }
            let row = state.selected.first().copied();
            let kept = |l: Option<usize>| l.and_then(|l| self.view.binary_search(&l).ok()).or(row);
            (state.anchor, state.cursor) = (kept(anchor), kept(cursor));
            row
        };
        self.selected = row.and_then(|r| self.view.get(r).copied());
        // (The last row, where the list was following: once the rows it
        // has now are laid out.)
        match row {
            Some(r) => self.list.reveal(cx, r),
            None if self.at_end => self.list.scroll_to_end(cx),
            None => {}
        }
        self.show_detail(cx);
        cx.invalidate();
        self.let_go_of_rest(start)
    }

    /// Drops up to 4,096 rows of the selections let go of, from the last
    /// one let go of.
    fn let_go_of_some(&mut self) {
        let Some(set) = self.spent.last_mut() else { return };
        for _ in 0..4096 {
            if set.pop_first().is_none() {
                break;
            }
        }
        if set.is_empty() {
            self.spent.pop();
        }
    }

    /// Drops what's left of the selections let go of while the slice
    /// begun at `start` lasts; whether none are left.
    fn let_go_of_rest(&mut self, start: Instant) -> bool {
        while !self.spent.is_empty() && start.elapsed() < self.slice {
            self.let_go_of_some();
        }
        self.spent.is_empty()
    }

    fn query_changed(&mut self, cx: &mut Cx<Self>) {
        self.restoring = None;
        self.before_context = None;
        self.query = Query::from_text(&self.settings.search);
        self.refilter(None, cx);
        self.store();
    }

    /// The search's text set from elsewhere (a filter's menu, Show in
    /// Context, Back): the field shows it.
    fn set_search(&mut self, text: String, cx: &mut Cx<Self>) {
        self.settings.search = text.clone();
        self.search.update(cx, |s, cx| s.set_text(text, cx));
    }

    fn take(&mut self, new: Vec<Line>, more: Vec<(usize, String)>, cx: &mut Cx<Self>) {
        let following = self.list.at_end();
        let mut detail = false;
        let mut grown = Vec::new();
        for (index, text) in more {
            if let Some(l) = self.lines.get_mut(index) {
                grown.push((index, l.message.len()));
                l.message.push('\n');
                l.message.push_str(&text);
                detail |= self.selected == Some(index);
            }
        }
        if !grown.is_empty() {
            // (Each line once, with its length before these.)
            grown.sort_unstable();
            grown.dedup_by_key(|g| g.0);
            detail |= self.judge_again(&grown);
        }
        // A line from past the day's end, Today asked for: the day may
        // have ended while the computer slept ([`Self::day_ended`]).
        let day_ended = self.query.since == Since::Today && new.iter().any(|l| l.time >= self.now.day_end);
        for mut l in new {
            if l.program.contains(['\r', '\n']) {
                l.program = olo_kit::files::display_basename(std::ffi::OsStr::new(l.program.as_ref())).into();
            }
            if self.query.in_time(&l, &self.now) {
                // (The Program menu's counts, as well as its programs.)
                self.facets = None;
                *self.programs.entry(l.program.clone()).or_default() += 1;
            }
            let i = self.lines.len();
            self.lines.push(l);
            if self.query.matches(&self.lines[i], &self.now) {
                if let Some(place) = &self.restoring {
                    let n = place.selected.partition_point(|span| span.end <= i);
                    if place.selected.get(n).is_some_and(|span| span.contains(&i)) {
                        self.list.state_mut().selected.insert(self.view.len());
                    }
                }
                self.view.push(i);
                self.count(i);
            }
        }
        if detail {
            self.show_detail(cx);
        }
        if day_ended && Now::get().midnight != self.now.midnight {
            cx.send(Msg::Midnight(self.now.day_end));
        }
        self.at_end = following;
        if self.restoring.is_none() && following && self.settings.live && !self.view.is_empty() {
            self.list.scroll_to_end(cx);
        }
        cx.invalidate();
    }

    /// Judges lines `grown`, more text having come for them, by the search
    /// again: each comes into the rows shown or goes (it stayed as it
    /// was), the warnings and errors counted with it, and so in a filter
    /// under way where it has been. The list's selection stays on its
    /// lines; a selected line that goes is no longer selected, and the
    /// line shown under the list is the one row still selected, as
    /// choosing them would make it. Whether that line changed. Each is
    /// looked through for the words the first time it grows under the
    /// query, then only as far as what came for it since (`grown` has
    /// each line's length before).
    fn judge_again(&mut self, grown: &[(usize, usize)]) -> bool {
        // The selected rows as lines, taken before the first row moves.
        let mut selection: Option<(Vec<usize>, Option<usize>, Option<usize>)> = None;
        for &(i, before) in grown {
            let l = &self.lines[i];
            let here = self.query.passes_filters(l, &self.now);
            let there = self.filter.as_ref().filter(|f| i < f.next).map(|f| f.query.passes_filters(l, &f.now));
            // (A filter under way has the query's words: `refilter`.)
            let words = (here || there == Some(true)) && words_hold(&self.query, &mut self.words_met, i, l, before);
            let shown = here && words;
            if shown != self.view.binary_search(&i).is_ok() {
                if selection.is_none() {
                    let state = self.list.state();
                    let line = |r: usize| self.view.get(r).copied();
                    selection = Some((state.selected.iter().filter_map(|&r| line(r)).collect(), state.anchor.and_then(line), state.cursor.and_then(line)));
                }
                // (A filter carrying the selection over begins again where
                // a row moved before those it has carried. One moved after
                // them leaves those where they were, and the rows selected
                // after them, set again below, stay at or after `next`. A
                // log written to as it went kept it from ending.)
                if let (Some(at), Some(m)) = (place(&mut self.view, (&mut self.warnings, &mut self.errors), i, l.level, shown), self.filter.as_mut().and_then(|f| f.merge.as_mut()))
                    && at < m.next
                {
                    m.stale = true;
                }
            }
            // (And where the filter's rows moved before those found, or
            // a line looked for and not found came into them.)
            if let (Some(f), Some(there)) = (self.filter.as_mut(), there)
                && let Some(at) = place(&mut f.view, (&mut f.warnings, &mut f.errors), i, l.level, there && words)
                && let Some(m) = &mut f.merge
                && (at < m.from || m.checked.is_some_and(|c| i <= c))
            {
                m.stale = true;
            }
        }
        let Some((selected, anchor, cursor)) = selection else { return false };
        let row = |l: usize| self.view.binary_search(&l).ok();
        {
            let mut state = self.list.state_mut();
            state.selected = selected.into_iter().filter_map(row).collect();
            state.anchor = anchor.and_then(row);
            state.cursor = cursor.and_then(row);
        }
        let line = self.list.state().single().and_then(|r| self.view.get(r).copied());
        if line == self.selected {
            return false;
        }
        self.selected = line;
        true
    }

    /// The selected line, whole, in the pane under the list; made when the
    /// pane shows, where the window is too short for it ([`DETAIL_ROOM`]).
    fn show_detail(&mut self, cx: &mut Cx<Self>) {
        self.detail_clock = clock_key();
        self.detail_stale = f32::from(cx.viewport_size().height) < DETAIL_ROOM;
        if self.detail_stale {
            return;
        }
        let (text, timestamp_len) = self
            .selected
            .and_then(|i| self.lines.get(i))
            .map(|l| {
                let program = if l.pid != 0 { olo_kit::tr!("{} ({})", l.program, olo_kit::tr!("Process {}", l.pid)) } else { l.program.to_string() };
                let when = model::display_time(l.time, None);
                (format!("{when} · {program} · {}\n\n{}", olo_kit::words::tr(l.level.name()), l.message), when.len())
            })
            .unwrap_or_default();
        let p = theme::palette();
        let words = self.query.words.clone();
        self.detail.update(cx, |d, cx| {
            let runs = (!text.is_empty()).then(|| highlighted(&text, timestamp_len, &d.font(), c(p.document_text), &p, &words));
            d.set_text(text, runs, cx);
        });
    }

    /// The list's selection changed.
    fn selection_changed(&mut self, cx: &mut Cx<Self>) {
        self.restoring = None;
        self.sel_gen.set(self.sel_gen.get() + 1);
        let line = self.list.state().single().and_then(|r| self.view.get(r).copied());
        self.selected = line;
        self.show_detail(cx);
        cx.invalidate();
    }

    fn place(&self) -> Place {
        let state = self.list.state();
        let line = |row: usize| self.view.get(row).copied();
        let mut selected = Vec::<Range<usize>>::new();
        let mut next = None;
        for &row in &state.selected {
            let Some(i) = line(row) else { continue };
            if next == Some(row)
                && let Some(span) = selected.last_mut()
            {
                span.end = i + 1;
            } else {
                selected.push(i..i + 1);
            }
            next = Some(row + 1);
        }
        let at = self.list.scroll().offset();
        let offset = (f32::from(at.x), f32::from(at.y));
        Place {
            selected,
            anchor: state.anchor.and_then(line),
            cursor: state.cursor.and_then(line),
            roving: state.roving,
            top: line((-offset.1 / m::LIST_ROW) as usize),
            offset,
            following: self.settings.live && self.list.at_end(),
        }
    }

    fn loaded(&mut self, cx: &mut Cx<Self>) {
        self.loaded = true;
        self.at_end = true;
        if let Some(place) = self.restoring.take() {
            let row = |i| self.view.binary_search(&i).ok();
            {
                let mut state = self.list.state_mut();
                state.anchor = place.anchor.and_then(row).or_else(|| state.single());
                state.cursor = place.cursor.and_then(row).or(state.anchor);
                state.roving = place.roving && state.cursor.is_some();
            }
            self.selection_changed(cx);
            let (x, y) = place.offset;
            let y = place.top.map_or(y, |i| y % m::LIST_ROW - self.view.partition_point(|&l| l < i) as f32 * m::LIST_ROW);
            self.list.scroll().set_offset_once_laid_out(cx, olo_kit::point(px(x), px(y)));
            self.at_end = place.following;
        }
        if self.at_end && !self.view.is_empty() {
            self.list.scroll_to_end(cx);
        }
        cx.invalidate();
    }

    /// The selected lines, as text.
    fn selected_text(&self) -> String {
        self.list
            .state()
            .selected
            .iter()
            .filter_map(|&r| self.view.get(r))
            .map(|&i| {
                let line = &self.lines[i];
                line_text(line, model::display_time(line.time, None))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Show every line from the selected one's time range, all programs
    /// and levels, around it.
    fn show_in_context(&mut self, cx: &mut Cx<Self>) {
        let Some(sel) = self.selected else { return };
        let saved = std::mem::take(&mut self.settings.search);
        self.set_search("program:all level:debug since:all".into(), cx);
        self.query = Query::from_text(&self.settings.search);
        self.before_context = Some(saved);
        self.refilter(Some(sel), cx);
    }

    fn back_from_context(&mut self, cx: &mut Cx<Self>) {
        if let Some(q) = self.before_context.take() {
            self.set_search(q, cx);
            self.query = Query::from_text(&self.settings.search);
            self.refilter(None, cx);
        }
    }

    /// Does menu command `command`; whether it is one of Log Viewer's
    /// ([`Command`]).
    fn do_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let Some(command) = Command::parse(command) else { return false };
        match command {
            Command::Copy => {
                let text = self.selected_text();
                if !text.is_empty() {
                    clipboard::write(ClipboardItem::new_string(text));
                }
            }
            Command::SelectAll => {
                let n = self.view.len();
                self.list.state_mut().select_all(n);
                // (Copy, Show in Context and the pane under the list follow:
                // they stayed as they were.)
                self.selection_changed(cx);
            }
            Command::Find => self.search.update(cx, |s, cx| s.focus(cx)),
            Command::Live => {
                self.settings.live = !self.settings.live;
                if self.settings.live {
                    self.at_end = true;
                    if !self.view.is_empty() {
                        self.list.scroll_to_end(cx);
                    }
                }
                self.store();
                cx.invalidate();
            }
            Command::Context => self.show_in_context(cx),
            Command::Back => self.back_from_context(cx),
            Command::OnlyProgram => {
                if let Some(sel) = self.selected {
                    let program = self.lines[sel].program.to_string();
                    let mut text = self.settings.search.clone();
                    search::set_filter(&mut text, model::KEYS, "program", &[&program]);
                    self.set_search(text, cx);
                    self.query_changed(cx);
                }
            }
            Command::End => {
                self.at_end = true;
                if !self.view.is_empty() {
                    self.list.scroll_to_end(cx);
                }
                cx.invalidate();
            }
            Command::Journal => self.read(None, cx),
            Command::OpenFile => {
                if olo_kit::raise(self.panel.as_ref()) {
                    return true;
                }
                let dir = self.source.as_ref().and_then(|p| p.parent()).map_or_else(|| std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from), PathBuf::from);
                let panel = FilePanel::open(dir).filters(vec![file_panel::Filter::new("Log Files").glob("*.log").glob("*.txt").glob("*.out"), file_panel::Filter::new("All Files").glob("*")], 0);
                // (The panel answers on its own looper: it tells this
                // window.)
                let to = cx.messenger();
                self.panel = Some(file_panel::show("Open Log File", panel, move |a| {
                    to.send(Msg::Opened(match a.result {
                        PanelResult::Chosen(path) => Some(path),
                        _ => None,
                    }));
                }));
            }
            Command::Close => {
                self.store();
                cx.close_window();
            }
            Command::Quit => {
                self.store();
                olo_kit::quit();
            }
            Command::File(path) => self.read(Some(path), cx),
        }
        true
    }

    /// The search's filters: Program (Olo's first, each with its lines in
    /// the query's time), Level and Time in the bar; `pid:` typed.
    fn facets(&mut self, cx: &mut Cx<Self>) -> Rc<Vec<Facet>> {
        use olo_kit::words::tr;
        let language = olo_kit::words::current().code;
        if let Some((made_in, f)) = &self.facets
            && *made_in == language
        {
            return f.clone();
        }
        let mut program = Facet::new("program", tr("Program")).any(tr("Olo Programs")).multiple().value("all", tr("All Programs"), None);
        let mut names: Vec<(&Arc<str>, &usize)> = self.programs.iter().collect();
        names.sort_by_key(|(n, _)| (!model::is_olo(n), n.to_lowercase()));
        for (name, n) in names {
            program = program.value(name.to_string(), name.to_string(), Some(*n));
        }
        let mut level = Facet::new("level", level_label()).any(tr(LEVELS[1].1));
        for ((_, label), code) in LEVELS.iter().zip(LEVEL_CODES) {
            level = level.value(code, tr(label), None);
        }
        let mut time = Facet::new("since", tr("Time")).any(tr("Since Startup"));
        for (since, label) in TIMES {
            time = time.value(since.code(), tr(label), None);
        }
        let facets = Rc::new(vec![program, level, time, Facet::new("pid", tr("Process")).typed_only()]);
        self.facets = Some((language, facets.clone()));
        let shown = facets.clone();
        self.search.update(cx, |s, cx| s.set_facets(shown, cx));
        facets
    }

    fn menus(&mut self, cx: &mut Cx<Self>) -> Vec<Menu> {
        // (Looked for again at most every two seconds.)
        if !self.screen_logs_pending && self.screen_logs.0.is_none_or(|t| t.elapsed().as_secs() >= 2) {
            self.screen_logs.0 = Some(Instant::now());
            let to = cx.messenger();
            self.screen_logs_pending = std::thread::Builder::new()
                .name("screen-logs".into())
                .spawn(move || {
                    to.send(Msg::ScreenLogs(screen_logs()));
                })
                .is_ok();
        }
        let screens = screen_logs_menu(&self.screen_logs.1, self.source.as_deref());
        vec![
            Menu::new("File").app_items(None).item("Journal", "journal").checked(self.source.is_none()).item("Open Log File…", "open-file").key("o").submenu(screens).close_quit(),
            Menu::new("Edit").item("Copy", "copy").key("c").enabled(self.selected.is_some()).item("Select All", "select-all").key("a").separator().item("Find…", "find").key("f"),
            Menu::new("View")
                .item("Live", "live")
                .key("l")
                .checked(self.settings.live)
                .item("Go to End", "end")
                .key("e")
                .separator()
                .item("Show in Context", "context")
                .key("k")
                .enabled(self.selected.is_some())
                .item("Back", "back")
                .key("[")
                .enabled(self.before_context.is_some()),
        ]
    }

    /// What the bar under the list says: the counts, and how it's going.
    fn status(&self) -> String {
        use olo_kit::words::{grouped_count, tr};
        let mut status = grouped_count(self.view.len() as u64, "1 line", "{n} lines");
        if self.warnings > 0 {
            status = olo_kit::tr!("{}, {}", status, grouped_count(self.warnings as u64, "1 warning", "{n} warnings"));
        }
        if self.errors > 0 {
            status = olo_kit::tr!("{}, {}", status, grouped_count(self.errors as u64, "1 error", "{n} errors"));
        }
        if !self.loaded && self.failed.is_none() {
            status = olo_kit::tr!("{} ({})", status, if self.source.is_some() { tr("Reading…") } else { tr("Reading the journal…") });
        } else if self.filter.is_some() {
            status = olo_kit::tr!("{} ({})", status, tr("Searching…"));
        }
        if self.before_context.is_some() {
            status = olo_kit::tr!("All lines around the selected one. {}", status);
        }
        status
    }

    fn list_view(&mut self, cx: &mut Cx<Self>) -> Element {
        // The message as wide as the rest of the list allows: the last
        // column fills what the others leave, and the list scrolls
        // sideways only when the window is too narrow for 200 points of
        // it. (Not worked out from the window's width: a live resize then
        // lays the window out again without making it again.)
        // A live file can stay open past midnight without a filter change.
        let today = olo_kit::when::local_day(olo_kit::when::now());
        let format = clock_key();
        let level_width = LEVELS.iter().map(|(level, _)| {
            let text = olo_kit::words::tr(level.name());
            f32::from(style::text_width(text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + 2.0 * m::CELL_INSET + 1.0
        }).fold(70.0, f32::max);
        let columns = vec![Column::new("Time", 194.0), Column::new("Program", 132.0), Column::new(SharedString::new(level_label()), level_width).fits_title(), Column::new("Message", MESSAGE_LEAST)];
        let empty = match (self.loaded, &self.source) {
            (true, _) => "No lines match.",
            (false, None) => "Reading the journal…",
            (false, Some(_)) => "Reading…",
        };
        ColumnListView::new(cx, "logs-lines", &self.list, columns, self.view.len(), move |logs: &Logs, cell, g| {
            let Some((i, l)) = logs.view.get(cell.row).and_then(|&i| Some((i, logs.lines.get(i)?))) else { return };
            // (The program's name is shared already and the level's is
            // fixed: neither is copied for a cell.)
            let text: SharedString = match cell.column {
                0 => model::display_time(l.time, Some(today)).into(),
                1 => SharedString::new(l.program.clone()),
                2 => SharedString::new_static(olo_kit::words::tr(l.level.name())),
                _ => message_text(l),
            };
            let p = theme::palette();
            match cell.column {
                2 => {
                    let color = match l.level {
                        _ if cell.selected => cell.text_color,
                        Level::Error => c(p.failure),
                        Level::Warning => c(p.warning),
                        _ => cell.text_color,
                    };
                    cell.text_with(g, text, style::ui_font(FontWeight::NORMAL), color);
                }
                3 if !cell.selected => {
                    let kinds = {
                        let mut kept = logs.spans.borrow_mut();
                        if kept.len() > SPANS_KEPT {
                            kept.clear();
                        }
                        kept.entry((i, l.message.len())).or_insert_with(|| highlight::spans(&text).into()).clone()
                    };
                    let runs = highlighted_as(&text, &kinds, &style::ui_font(FontWeight::NORMAL), cell.text_color, &p, &logs.query.words);
                    cell.text_runs(g, text, &runs);
                }
                _ => cell.text(g, text),
            }
        })
        .empty_text(empty)
        // A line is as it was read: drawn again only when what the search
        // marks in it, or the day it's counted from, changes (typing in
        // the search redraws only the lines it marks).
        .row_key(move |logs: &Logs, row| {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            if let Some(&i) = logs.view.get(row)
                && let Some(l) = logs.lines.get(i)
            {
                let marked = search::found(l.first_line(), &logs.query.words);
                (i, l.time, l.pid, l.message.as_ptr() as usize, l.message.len(), today, format, marked).hash(&mut h);
            }
            h.finish()
        })
        .on_select({
            // (Counted as it happens, before the message: [`Merge`].)
            let (changes, selected) = (self.sel_gen.clone(), cx.msg_with(|_: &()| Msg::Selected));
            move |e: &(), cx: &mut olo_kit::WindowCx| {
                changes.set(changes.get() + 1);
                selected(e, cx);
            }
        })
        .on_context(cx.msg_with(|(row, at): &(usize, Point<Pixels>)| Msg::Context(*row, *at)))
        .into_element()
    }
}

/// The window's title for what it reads.
fn title_of(source: Option<&std::path::Path>) -> String {
    let title = olo_kit::words::tr(TITLE);
    match source {
        Some(path) => olo_kit::tr!("{} · {}", path.file_name().map(olo_kit::files::display_basename).unwrap_or_default(), title),
        None => title.into(),
    }
}

/// One line of words in the panel's colour, cut to its width, said to
/// agents as a label.
fn said(text: String, centred: bool) -> Element {
    let look = style::key((&text, centred));
    canvas(move |g, b| {
        let p = theme::palette();
        let (x, align) = if centred { (b.center().x, style::Align::Center) } else { (b.left(), style::Align::Left) };
        style::label_fit(g, x, b.center().y, align, text.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), c(p.panel_text), b.size.width);
        agent::record(g, agent::Node::label(text.clone(), b));
    })
    .paint_key(look)
}

impl View for Logs {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::ScreenLogs(logs) => {
                self.screen_logs_pending = false;
                self.screen_logs.0 = Some(Instant::now());
                if self.screen_logs.1 != logs {
                    self.screen_logs.1 = logs;
                    cx.invalidate();
                }
            }
            Msg::Read(generation, update) => {
                if generation != self.generation.load(Ordering::SeqCst) {
                    return;
                }
                match update {
                    Update::Lines { new, more } => self.take(new, more, cx),
                    Update::Loaded => self.loaded(cx),
                    Update::Failed(why) => {
                        self.failed = Some(why);
                        cx.invalidate();
                    }
                }
            }
            // A slice, then everything else's turn (the looper's queue),
            // until done.
            Msg::FilterOn(n) => {
                if n == self.filters && !self.filter_on(cx) {
                    cx.send(Msg::FilterOn(n));
                }
            }
            Msg::Tick(n) => {
                if n != self.ticks || !self.ticking {
                    return;
                }
                if self.filter.is_none() {
                    self.refilter(None, cx);
                } else {
                    self.tick(cx);
                }
            }
            Msg::Midnight(end) => {
                if self.midnight_due == Some(end) {
                    self.midnight_due = None;
                }
                if self.query.since == Since::Today && end == self.now.day_end {
                    self.day_ended(cx);
                }
            }
            Msg::Searched => {
                self.settings.search = self.search.read(cx).text(cx).to_owned();
                self.query_changed(cx);
            }
            Msg::Selected => self.selection_changed(cx),
            Msg::Context(row, at) => {
                if !self.list.state().selected.contains(&row) {
                    self.list.state_mut().select(row);
                }
                self.selection_changed(cx);
                let program = self.view.get(row).map(|&i| self.lines[i].program.to_string()).unwrap_or_default();
                let menu = Menu::new("").item("Copy", "copy").item("Show in Context", "context").item(olo_kit::tr!("Show Only {}", program), "only-program");
                let chose = cx.msg_with(|command: &str| Msg::Command(command.to_owned()));
                menu::context_menu(cx, menu, at, chose);
            }
            Msg::Command(command) => {
                self.do_command(&command, cx);
            }
            Msg::Opened(path) => {
                self.panel = None;
                if let Some(path) = path {
                    self.read(Some(path), cx);
                }
            }
            Msg::Launch(query, file) => {
                // A log file to read (from Tracker, or `olo-logs FILE`).
                if let Some(path) = file {
                    self.read(Some(path), cx);
                }
                // A search to show (Olo Doctor's "Viewer crashed").
                if let Some(q) = query {
                    self.set_search(q, cx);
                    self.query_changed(cx);
                }
                cx.activate_window();
            }
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        self.do_command(command, cx)
    }

    /// Its settings kept as it ends, by hand or for an upgrade.
    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.store();
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        self.store();
        serde_json::to_string(&Saved {
            source: self.source.clone().map(Into::into),
            search: self.search.read(cx).text(cx).to_owned(),
            live: self.settings.live,
            before_context: self.before_context.clone(),
            place: self.restoring.clone().unwrap_or_else(|| self.place()),
        })
        .ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let detail_shown = f32::from(cx.viewport_size().height) >= DETAIL_ROOM;
        let clock = clock_key();
        if self.detail_clock.0 != clock.0 {
            cx.set_window_title(self.title());
        }
        if self.detail_clock != clock || (self.detail_stale && detail_shown) {
            self.show_detail(cx);
        }
        let bar = MenuBar::of(self, cx, |v, cx| v.menus(cx));

        // The search and the filters' menus: in one row when there's
        // room, else the menus under the search (the kit's search header).
        let facets = self.facets(cx);
        // (The width it was laid out at: the window's only until it was.)
        let width = search::header_width(cx, "logs").unwrap_or_else(|| f32::from(cx.viewport_size().width) - 2.0 * m::WINDOW_INSET);
        let controls = search::header(cx, &self.search, "logs", facets, width).min_field(260.0).indent(search::list_indent(cx));

        let list = match &self.failed {
            Some(why) => div().flex_1().min_h_0().child(said(why.clone(), true).size_full()),
            None => {
                let list = self.list_view(cx);
                div().flex_1().min_h_0().child(list)
            }
        };

        // The counts, and Live; Back after Show in Context.
        let mut foot = div().flex().flex_row().items_center().gap(px(m::SPACING)).h(px(m::CONTROL_HEIGHT));
        if self.before_context.is_some() {
            foot = foot.child(div().w(px(80.0)).child(Button::new("Back").on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("back".into())))));
        }
        foot = foot.child(said(self.status(), false).flex_1().h_full());
        // (At least 64 points, as wide as its words: Spanish's "En
        // directo" ran within 11 points of the window's edge.)
        foot = foot.child(div().min_w(px(64.0)).flex().justify_center().child(CheckBox::new("Live", self.settings.live).on_toggle(cx.msg_with(|_: &bool| Msg::Command("live".into())))));

        let detail = detail_shown.then(|| div().h(px(DETAIL)).child(&self.detail));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(div().flex_1().min_h_0().p(px(m::WINDOW_INSET)).flex().flex_col().gap(px(m::SPACING)).child(controls).child(list).children(detail).child(foot))
    }
}

/// The window's arguments: `--query TEXT` (the search to show) and a
/// log file to read, named from `cwd` (the launching process's working
/// directory) as it was given, its bytes whether UTF-8 or not. A link
/// stays a link: a log whose link is pointed at another file is followed
/// there, as `--print` follows it. (Made canonical at a launch, the
/// window kept to the file the link named first.)
fn window_args<A: AsRef<std::ffi::OsStr>>(args: &[A], cwd: Option<&std::path::Path>) -> (Option<String>, Option<PathBuf>) {
    let (mut query, mut file) = (None, None);
    let mut it = args.iter().map(AsRef::as_ref);
    while let Some(a) = it.next() {
        if a == "--query" {
            query = it.next().map(|q| q.to_string_lossy().into_owned());
        } else if !a.as_encoded_bytes().starts_with(b"-") && file.is_none() {
            file = Some(PathBuf::from(a));
        }
    }
    let file = file.map(|f| {
        let f = cwd.map_or_else(|| f.clone(), |c| c.join(&f));
        log_path(&f)
    });
    (query, file)
}

/// After the working directory is removed, getcwd fails but a name
/// such as ../app.log can still be read through the process's directory.
fn log_path(path: &std::path::Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| std::path::Path::new("/proc/self/cwd").join(path))
}

/// `--print`: the query's lines on standard output, for agents and
/// scripts. A log's name is taken as its bytes; the rest is search text.
fn print(args: &[std::ffi::OsString]) -> i32 {
    print_with(args, std::io::stdout().lock(), reader::Wake::default())
}

/// [`print`] to `out`, following as `wake` says (a test's way in).
fn print_with(args: &[std::ffi::OsString], out: impl std::io::Write, wake: reader::Wake) -> i32 {
    // The flags say it as filters, and --query as typed in the search.
    let mut text = String::new();
    let (mut json, mut follow) = (false, false);
    let mut file: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(a) = a.to_str() else { return usage() };
        match a {
            "--print" => {}
            "--json" => json = true,
            "--follow" => follow = true,
            // (A `--file` with nothing after it read the journal instead.)
            "--file" => match it.next() {
                Some(f) => file = Some(PathBuf::from(f)),
                None => return usage(),
            },
            "--all-programs" => search::set_filter(&mut text, model::KEYS, "program", &["all"]),
            "--since" => match Since::parse(&value()) {
                Some(s) => search::set_filter(&mut text, model::KEYS, "since", &[&s.code()]),
                None => return usage(),
            },
            "--level" => match Level::parse(&value()) {
                Some(l) => search::set_filter(&mut text, model::KEYS, "level", &[LEVEL_CODES[LEVELS.iter().position(|(x, _)| *x == l).unwrap_or(1)]]),
                None => return usage(),
            },
            "--program" => search::set_filter(&mut text, model::KEYS, "program", &[&value()]),
            "--find" => text = format!("{text} {}", search::quote(&value())),
            "--query" => text = format!("{text} {}", value()),
            _ => return usage(),
        }
    }
    // A name given from the folder it's run in is followed from there:
    // the watch can't watch a relative name's folder, so a link named so
    // went unheard when pointed at another file. (A link stays a link.)
    let file = file.as_deref().map(log_path);
    let now = Now::get();
    let q = Query::from_text(&text);
    // (Nothing from before what is asked for is read: `--since 10m` of a
    // journal of gigabytes read all of it first, a minute before a line.)
    let from = q.since.from(&now);
    let mut printer = Printer::new(out, q, now, json, follow);
    let mut status = 0;
    let mut on = |u: Update| match u {
        Update::Failed(why) => {
            eprintln!("olo-logs: {why}");
            status = 1;
            false
        }
        u => printer.take(u),
    };
    match &file {
        Some(path) => reader::run_file(path, follow, wake, &mut on),
        None => reader::run(follow, from, wake, &mut on),
    }
    status
}

/// `--print`'s lines, written as they can be: a line's continuations come
/// after it, so a line is written once nothing more can be added to it.
/// Read once (no `--follow`), that is when all is read, and every line is
/// whole. Followed, lines go out as they are read, the newest held back
/// until a look finds nothing more: what is there already isn't kept
/// waiting for the whole journal to be read (a script that followed saw
/// nothing for a minute, BUG-13), and what has gone out is let go of (a
/// follower's memory doesn't grow with the journal). A continuation that
/// comes once its line has gone out (a log file's last line, ended only
/// when the file is replaced; a frame of a process that wrote a line
/// before another's) is written still, as its own line; one that makes a
/// line its words kept back match writes that line whole then.
struct Printer<W: std::io::Write> {
    out: W,
    query: Query,
    now: Now,
    json: bool,
    follow: bool,
    /// The lines not written yet; the journal's first `gone` have been.
    lines: Vec<Line>,
    gone: usize,
    loaded: bool,
    /// Lines let go of, following, for what may still continue them.
    recent: Recent,
}

/// What `--print --follow` keeps of the lines it let go of, for what may
/// still continue them: each process's last line, the one the journal
/// joins its continuations to ([`model::Builder`]; a log file's lines are
/// all process 0's, so its last), if it was written or only its words
/// kept it back. Bounded as the journal's builder is: no more than 4097
/// processes besides process 0, no line kept back past `LONGEST`, and
/// those kept back no more than `WITHHELD` all told.
#[derive(Default)]
struct Recent {
    /// By index.
    lines: std::collections::HashMap<usize, Kept>,
    /// Each process's last line's index, up to 4097 processes (cleared
    /// past 4096 before the next, as the builder's), process 0's apart,
    /// which the journal never continues and a log file's lines all are.
    latest: std::collections::HashMap<u32, usize>,
    zero: Option<usize>,
    /// The bytes of the messages of the lines kept back.
    withheld: usize,
}

/// The most `--print --follow` keeps of the lines only their words keep
/// back, all told: past it, the longest is let go of first.
const WITHHELD: usize = 16 << 20;

/// A line `--print --follow` let go of, as [`Recent`] keeps it.
enum Kept {
    /// Written: its time, program, pid and level, for what continues it
    /// (its message isn't kept).
    Written(Line),
    /// Kept back by its words alone: the line, and which of the words it
    /// has ([`Query::words_of`]).
    Withheld(Line, Vec<bool>),
}

impl Recent {
    /// Line `index`, of process `pid`, is that process's last: `kept`, if
    /// what continues it can still be written.
    fn keep(&mut self, index: usize, pid: u32, kept: Option<Kept>) {
        let old = if pid == 0 {
            self.zero.replace(index)
        } else {
            if self.latest.len() > 4096 {
                let gone: Vec<usize> = self.latest.drain().map(|(_, i)| i).collect();
                for i in gone {
                    self.forget(i);
                }
            }
            self.latest.insert(pid, index)
        };
        if let Some(old) = old {
            self.forget(old);
        }
        if let Some(kept) = kept {
            if let Kept::Withheld(l, _) = &kept {
                self.withheld += l.message.len();
            }
            self.lines.insert(index, kept);
            self.trim();
        }
    }

    /// Lets go of line `i`.
    fn forget(&mut self, i: usize) {
        if let Some(Kept::Withheld(l, _)) = self.lines.remove(&i) {
            self.withheld -= l.message.len();
        }
    }

    /// Lets go of the longest lines kept back while those hold more than
    /// `WITHHELD`.
    fn trim(&mut self) {
        while self.withheld > WITHHELD {
            let longest = self.lines.iter().filter_map(|(&i, k)| if let Kept::Withheld(l, _) = k { Some((l.message.len(), i)) } else { None }).max();
            let Some((_, i)) = longest else { break };
            self.forget(i);
        }
    }

    /// How many bytes of messages it holds.
    #[cfg(test)]
    fn held(&self) -> usize {
        self.lines.values().map(|(Kept::Written(l) | Kept::Withheld(l, _))| l.message.len()).sum()
    }
}

/// `l` as `--print` writes it (`--json`'s, else text), on the day `now`
/// is in.
fn printed(l: &Line, json: bool, now: &Now) -> String {
    if json { json_line(l, &l.message) } else { line_text(l, model::format_time(l.time, (now.midnight, now.day_end))) }
}

impl<W: std::io::Write> Printer<W> {
    fn new(out: W, query: Query, now: Now, json: bool, follow: bool) -> Printer<W> {
        Printer { out, query, now, json, follow, lines: Vec::new(), gone: 0, loaded: false, recent: Recent::default() }
    }

    /// False once nothing reads what is written (or the journal failed).
    fn take(&mut self, update: Update) -> bool {
        match update {
            Update::Lines { new, more } => {
                let idle = new.is_empty() && more.is_empty();
                for (i, text) in more {
                    if let Some(l) = i.checked_sub(self.gone).and_then(|i| self.lines.get_mut(i)) {
                        l.message.push('\n');
                        l.message.push_str(&text);
                    } else if !self.write_more(i, &text) {
                        return false;
                    }
                }
                self.lines.extend(new);
                if !self.follow && !self.loaded {
                    return true;
                }
                let held = usize::from(!idle && self.newest_waits());
                self.write(self.lines.len() - held)
            }
            Update::Loaded => {
                self.loaded = true;
                // (Followed, the newest waits for the next look, as ever.)
                let held = usize::from(self.follow && self.newest_waits());
                self.write(self.lines.len() - held)
            }
            Update::Failed(_) => false,
        }
    }

    /// Whether the newest line it holds may wait for what continues it: one
    /// no longer than `LONGEST`. Past that it goes out (or is let go of,
    /// as the query says), and what continues it after goes out as its
    /// own line ([`Self::write_more`]). (It grew with every frame of a
    /// process that never paused for a look.)
    fn newest_waits(&self) -> bool {
        self.lines.last().is_some_and(|l| l.message.len() <= reader::LONGEST)
    }

    /// Writes the first `count` lines it holds (those the query lets
    /// through) and lets go of them.
    fn write(&mut self, count: usize) -> bool {
        for (k, mut l) in self.lines.drain(..count).enumerate() {
            let written = self.query.matches(&l, &self.now);
            if written && writeln!(self.out, "{}", printed(&l, self.json, &self.now)).is_err() {
                return false;
            }
            if self.follow {
                let (index, pid) = (self.gone + k, l.pid);
                let kept = if written {
                    l.message = String::new();
                    Some(Kept::Written(l))
                } else if l.message.len() <= reader::LONGEST && self.query.passes_filters(&l, &self.now) {
                    self.query.words_of(&l).map(|met| Kept::Withheld(l, met))
                } else {
                    None
                };
                self.recent.keep(index, pid, kept);
            }
        }
        self.gone += count;
        self.out.flush().is_ok()
    }

    /// Writes `text`, which continues line `i`, gone already. Where that
    /// line was written: as it would have gone out with it, on a line of
    /// its own, and in JSON as that line's time, program, pid and level
    /// with `text` as the message, unless `text` has a word the query
    /// leaves out. Where only the line's words kept it back: the line
    /// whole, once with `text` they let it through, though `text` takes
    /// it past `LONGEST` (what is kept back is bounded, not what goes
    /// out), and let go of then; it is let go of without being written
    /// when `text` has a word the query leaves out, or would make it
    /// longer than `LONGEST`, or those kept back past `WITHHELD`.
    fn write_more(&mut self, i: usize, text: &str) -> bool {
        let out = match self.recent.lines.get_mut(&i) {
            None => return true,
            Some(Kept::Written(l)) => {
                if self.query.leaves_out(text) {
                    return true;
                }
                if self.json { json_line(l, text) } else { text.to_owned() }
            }
            Some(Kept::Withheld(l, met)) => {
                let all = self.query.more_words(met, &l.message, text);
                if all.is_none() || (all == Some(false) && l.message.len() + 1 + text.len() > reader::LONGEST) {
                    self.recent.forget(i);
                    return true;
                }
                if all == Some(false) {
                    l.message.push('\n');
                    l.message.push_str(text);
                    self.recent.withheld += 1 + text.len();
                    self.recent.trim();
                    return true;
                }
                self.recent.withheld -= l.message.len();
                l.message.push('\n');
                l.message.push_str(text);
                let out = printed(l, self.json, &self.now);
                l.message = String::new();
                let written = Kept::Written(l.clone());
                self.recent.lines.insert(i, written);
                out
            }
        };
        writeln!(self.out, "{out}").is_ok() && self.out.flush().is_ok()
    }
}

/// `l` as a line of `--print --json`, with `message` as its message.
fn json_line(l: &Line, message: &str) -> String {
    serde_json::json!({ "time": iso_time(l.time), "program": &*l.program, "pid": l.pid, "level": l.level, "message": message }).to_string()
}

fn usage() -> i32 {
    eprintln!(
        "usage: olo-logs --print [--query TEXT] [--since 30s|10m|2h|1d|today|boot|all] [--level debug|info|warning|error]\n                    [--program NAME | --all-programs] [--find TEXT] [--json] [--follow] [--file LOG]\n       olo-logs [--query TEXT] [LOG]   (the journal, or a log file such as an Agent Screen's)\n  TEXT as in the search: words, \"phrases\", -word, program:a,b (or all), -program:x, level:, since:, pid:"
    );
    2
}

/// `micros` as UTC, ISO 8601 with milliseconds.
fn iso_time(micros: u64) -> String {
    let t = (micros / 1_000_000) as libc::time_t;
    // SAFETY: gmtime_r writes into the zeroed tm we own.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::gmtime_r(&t, &mut tm);
        tm
    };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec, (micros / 1000) % 1000)
}

fn open_logs(mut settings: Settings, mut source: Option<PathBuf>, restored: Option<String>) -> WindowHandle<Logs> {
    let saved = restored.and_then(|s| serde_json::from_str::<Saved>(&s).ok()).map(|saved| {
        source = saved.source.map(Into::into);
        settings.search = saved.search;
        settings.live = saved.live;
        (saved.before_context, saved.place)
    });
    let title = title_of(source.as_deref());
    olo_kit::open_window(WindowOptions::new(title, 820.0, 520.0).min_size(MIN_WIDTH, MIN_HEIGHT).keep_size("main"), move |cx| {
        let mut logs = Logs::new(settings, source, cx);
        if let Some((before, place)) = saved {
            logs.before_context = before;
            logs.restoring = Some(place);
        }
        logs
    })
}

fn main() {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    // (As the bytes given: a log's name needn't be UTF-8, and `args()`
    // panicked on one that wasn't.)
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "--print") {
        std::process::exit(print(&args));
    }
    // A launch is handed to the copy running as text. A name that isn't
    // UTF-8 can't be, so this process opens it beside that copy, which
    // goes on taking launches (as a copy of its own asked for does).
    let text: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(str::to_owned)).collect();
    // A copy already running cannot resolve a path from our deleted folder.
    let cwd = std::env::current_dir().ok();
    if cwd.is_some() && text.is_some_and(|args| instance::forward(APP_ID, &args)) {
        return;
    }
    olo_kit::run(APP_ID, move |app| {
        instance::listen(APP_ID, olo_kit::proxy());
        let mut settings: Settings = olo_kit::store::load(&settings_path()).unwrap_or_default();
        // From before the search was one text.
        if let Some(old) = settings.query.take() {
            settings.search = old.text();
        }
        // A search's words are for now; its filters stay.
        settings.search = search::filters_only(&settings.search, model::KEYS);
        // A log file named on the command line, else the journal.
        let (query, source) = window_args(&args, cwd.as_deref());
        if let Some(q) = query {
            settings.search = q;
        }
        let window = open_logs(settings, source, olo_kit::restored_state());
        // Launched again: the window comes forward, with the search and
        // the log asked for.
        olo_kit::message_handler(app, move |message, _| {
            if let Ok(launch) = message.downcast::<Launch>() {
                let (query, file) = window_args(&launch.args, launch.cwd.as_deref());
                window.messenger().send(Msg::Launch(query, file));
            }
        });
    });
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex, OnceLock, mpsc};

    type ScanGate = (mpsc::Sender<()>, Mutex<bool>, Condvar);
    static SCAN_GATE: OnceLock<ScanGate> = OnceLock::new();

    pub(super) fn hold_log_scan() {
        let Some((entered, released, wake)) = SCAN_GATE.get() else { return };
        let _ = entered.send(());
        drop(wake.wait_while(released.lock().unwrap(), |released| !*released).unwrap());
    }

    #[test]
    fn reload_keeps_the_open_log_search_selection_and_scroll() {
        use super::{Logs, Settings};
        use olo_kit::lint::{self, drawn, until_drawn};
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().unwrap();
        if lint::own_program_with("tests::reload_keeps_the_open_log_search_selection_and_scroll", |cmd| {
            cmd.current_dir(dir.path()).env("HOME", dir.path()).env("XDG_CONFIG_HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path());
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let source = dir.path().join(std::ffi::OsStr::from_bytes(b"screen-\xff.log"));
        let lines: String = (0..120).map(|i| format!("found {i}\nomitted {i}\n")).collect();
        std::fs::write(&source, lines).unwrap();
        let search = "since:all found";
        let settings = Settings { search: search.into(), live: false, ..Default::default() };
        let window = super::open_logs(settings, Some(source.clone()), None);
        until_drawn(&window, "the log", |logs, _| logs.loaded || logs.failed.is_some());
        drawn(&window, |cx| {
            cx.update_main_view::<Logs, _>(|logs, cx| {
                assert_eq!(logs.view.len(), 120);
                logs.list.state_mut().select(29);
                logs.list.state_mut().selected.insert(31);
                logs.selection_changed(cx);
                logs.list.scroll().set_offset_once_laid_out(cx, olo_kit::point(super::px(0.), super::px(-405.)));
            })
            .unwrap()
        });
        lint::settle(&window);
        let saved = drawn(&window, |cx| cx.save_state());
        window.close();
        // The original launch named a different file and had no query.
        let old = dir.path().join("original.log");
        std::fs::write(&old, "another log\n").unwrap();
        let next = super::open_logs(Settings::default(), Some(old), saved);
        until_drawn(&next, "the restored log", |logs, _| logs.loaded || logs.failed.is_some());
        lint::settle(&next);
        let (path, query, live, rows, scroll) = drawn(&next, |cx| {
            cx.update_main_view::<Logs, _>(|logs, cx| {
                (logs.source.clone(), logs.search.read(cx).text(cx).to_owned(), logs.settings.live, logs.selected_text(), f32::from(logs.list.scroll().offset().y))
            })
            .unwrap()
        });
        next.close();
        assert_eq!(path, Some(source));
        assert_eq!(query, search);
        assert!(!live);
        assert_eq!(rows.lines().count(), 2);
        assert!(rows.contains("found 29") && rows.contains("found 31"));
        assert_eq!(scroll, -405.);
    }

    #[test]
    fn print_reads_a_relative_log_from_a_deleted_folder() {
        let Some(dir) = run_alone(("app.log", "one line\n"), &[]) else { return };
        let gone = dir.join("gone");
        std::fs::create_dir(&gone).unwrap();
        std::env::set_current_dir(&gone).unwrap();
        std::fs::remove_dir(gone).unwrap();
        let args = ["--print", "--file", "../app.log"].map(std::ffi::OsString::from);
        let mut out = Vec::new();
        assert_eq!(super::print_with(&args, &mut out, super::reader::Wake::default()), 0);
        assert!(String::from_utf8(out).unwrap().contains("one line"));
    }

    #[test]
    fn recorder_fix1_log_discovery_leaves_the_window_looper_free() {
        use std::time::Duration;
        let Some(root) = run_alone(("source.log", "hello\n"), &[]) else { return };
        let _lint = olo_kit::lint::Lint::new();
        let (entered, scans) = mpsc::channel();
        SCAN_GATE.set((entered, Mutex::new(false), Condvar::new())).unwrap();
        let window = olo_kit::open_window(super::WindowOptions::new("Logs", 800.0, 520.0), move |cx| super::Logs::new(super::Settings::default(), Some(root.join("source.log")), cx));
        scans.recv_timeout(Duration::from_secs(5)).unwrap();
        let (sent, completed) = mpsc::channel();
        window.update(move |view, cx| {
            let _ = view.menus(cx);
            let _ = view.menus(cx);
            sent.send(()).unwrap();
        });
        let responsive = completed.recv_timeout(Duration::from_secs(1)).is_ok();
        let duplicate = scans.try_recv().is_ok();
        let (_, released, wake) = SCAN_GATE.get().unwrap();
        *released.lock().unwrap() = true;
        wake.notify_all();
        assert!(responsive && !duplicate, "log discovery blocked the window or started again while pending");
    }
    #[test]
    fn screen_menu_lists_program_recorder_and_legacy_logs() {
        crate::test_language::in_language("en", || {
            let fixture = tempfile::tempdir().unwrap();
            let runtime = fixture.path().join("olo-screens");
            let logs = [("qa", "logs/qa.log"), ("qa · Recorder", "logs/recorders/qa.log"), ("qa · editor", "logs/programs/qa/editor.log"), ("legacy", "logs/legacy.log"), ("older", "older.log")];
            for (_, file) in logs {
                let path = runtime.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, []).unwrap();
            }
            std::os::unix::fs::symlink("qa", runtime.join("logs/programs/alias")).unwrap();
            std::os::unix::fs::symlink("qa.log", runtime.join("logs/alias.log")).unwrap();
            std::fs::create_dir(runtime.join("logs/not-a-file.log")).unwrap();
            let listed: std::collections::BTreeMap<_, _> = super::screen_log_labels(&super::screen_logs_in(&runtime)).into_iter().map(|(label, path)| (label, path.clone())).collect();
            let expected = logs.into_iter().map(|(name, file)| (name.to_owned(), runtime.join(file))).collect();
            assert_eq!(listed, expected);
        });
    }

    #[test]
    fn recorder_fix1_menu_labels_are_single_line_and_distinct() {
        crate::test_language::in_language("en", || {
            use super::Command;
            let directory = tempfile::tempdir().unwrap();
            let runtime = directory.path().join("olo-screens");
            let files = [
                ("qa (logs/qa.log)", "logs/qa.log"),
                // Other log names can spell both the path suffix and
                // the first number added to tell it apart.
                ("qa (qa.log) · 3", "qa.log"),
                ("qa (qa.log)", "logs/qa (qa.log).log"),
                ("qa (qa.log) · 2", "logs/qa (qa.log) · 2.log"),
                ("qa · chrome", "logs/programs/qa/chrome.log"),
                ("qa · Recorder (logs/recorders/qa.log)", "logs/recorders/qa.log"),
                ("qa · Recorder (logs/programs/qa/Recorder.log)", "logs/programs/qa/Recorder.log"),
                ("qa · foo bar (logs/programs/qa/foo\\nbar.log)", "logs/programs/qa/foo\nbar.log"),
                ("qa · foo bar (logs/programs/qa/foo bar.log)", "logs/programs/qa/foo bar.log"),
                ("legacy copy", "logs/legacy\r\ncopy.log"),
            ];
            for (_, file) in files {
                let path = runtime.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, []).unwrap();
            }
            let logs = super::screen_logs_in(&runtime);
            let source = runtime.join("qa.log");
            let menu = super::screen_logs_menu(&logs, Some(&source));
            let expected: std::collections::BTreeMap<_, _> = files.into_iter().map(|(label, file)| (label.to_owned(), runtime.join(file))).collect();
            let mut listed = std::collections::BTreeMap::new();
            for item in menu.items {
                let olo_kit::menu::MenuItem::Action(action) = item else {
                    panic!("only log actions are expected");
                };
                let Some(Command::File(path)) = Command::parse(&action.command) else {
                    panic!("not a file command");
                };
                assert_eq!(action.checked, path == source);
                assert!(listed.insert(action.label.to_string(), path).is_none());
            }
            assert_eq!(listed, expected);
        });
    }

    #[test]
    fn recorder_fix2_menu_commands_keep_raw_path_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::path::PathBuf;
        crate::test_language::in_language("en", || {
            let directory = tempfile::tempdir().unwrap();
            let runtime = directory.path().join(std::ffi::OsStr::from_bytes(b"root-\xff"));
            let logs = runtime.join("logs");
            std::fs::create_dir_all(&logs).unwrap();
            let files = [
                ("qa", logs.join("qa.log")),
                ("old-� (logs/old-\\xFE.log)", logs.join(std::ffi::OsStr::from_bytes(b"old-\xfe.log"))),
                ("old-� (logs/old-\\xFF.log)", logs.join(std::ffi::OsStr::from_bytes(b"old-\xff.log"))),
            ];
            for (_, path) in &files {
                std::fs::write(path, []).unwrap();
            }
            let source = &files[1].1;
            let menu = super::screen_logs_menu(&super::screen_logs_in(&runtime), Some(source));
            let mut listed = std::collections::BTreeMap::new();
            for item in menu.items {
                let olo_kit::menu::MenuItem::Action(action) = item else { panic!("expected a log action") };
                let Some(super::Command::File(path)) = super::Command::parse(&action.command) else { panic!("expected a file command") };
                assert_eq!(action.checked, path == *source);
                assert!(listed.insert(action.label.to_string(), path).is_none());
            }
            let expected = files.into_iter().map(|(label, path)| (label.to_owned(), path)).collect();
            assert_eq!(listed, expected);
            assert_eq!(super::Command::parse("file-hex:72656c61746976652fff"), Some(super::Command::File(PathBuf::from(std::ffi::OsStr::from_bytes(b"relative/\xff")))));
            assert_eq!(super::Command::parse("file:hex:abc"), Some(super::Command::File("hex:abc".into())));
            for malformed in ["file-hex:", "file-hex:0", "file-hex:gg", "file-hex:00"] {
                assert_eq!(super::Command::parse(malformed), None);
            }
        });
    }

    #[test]
    fn recorder_fix2_multiline_program_filters_paint_and_match() {
        use std::time::{Duration, Instant};
        let Some(root) = run_alone(("olo-screens/logs/programs/qa/foo\nbar.log", "test log contents\n"), &[]) else { return };
        let _lint = olo_kit::lint::Lint::new();
        let path = root.join("olo-screens/logs/programs/qa/foo\nbar.log");
        let window =
            olo_kit::open_window(super::WindowOptions::new("Logs", 800.0, 520.0), move |cx| super::Logs::new(super::Settings { search: "since:all".into(), live: false, query: None }, Some(path), cx));
        let until = Instant::now() + Duration::from_secs(10);
        while !olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("test log contents"))) {
            assert!(Instant::now() < until, "the fixture log never appeared");
            std::thread::sleep(Duration::from_millis(10));
        }
        let (sent, done) = mpsc::channel();
        window.update(move |view, cx| {
            view.selected = Some(view.view[0]);
            assert!(view.do_command("only-program", cx));
            sent.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        olo_kit::lint::settle(&window);
        let (sent, done) = mpsc::channel();
        window.update(move |view, cx| {
            assert!(!view.settings.search.contains(['\r', '\n']));
            assert!(view.settings.search.contains("foo bar"));
            assert_eq!(view.view, [0]);
            view.set_search("since:all".into(), cx);
            view.query_changed(cx);
            let facets = view.facets(cx);
            let program = facets[0].values.iter().find(|value| value.label == "foo bar").unwrap();
            let mut text = view.settings.search.clone();
            super::search::set_filter(&mut text, super::model::KEYS, "program", &[&program.value]);
            view.search.update(cx, |field, cx| field.choose(text, cx));
            sent.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        olo_kit::lint::settle(&window);
        let (sent, done) = mpsc::channel();
        window.update(move |view, _| {
            assert!(!view.settings.search.contains(['\r', '\n']));
            assert!(view.settings.search.contains("foo bar"));
            assert_eq!(view.view, [0]);
            sent.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn local_panels_print_keeps_the_same_bytes_after_a_language_change() {
        use super::{Level, Line, Now, Printer, Query};
        crate::test_language::in_language("en", || {
            let report = |json| {
                let line = Line { time: 1_794_669_660_007_000, program: "olo-tracker".into(), pid: 7, level: Level::Warning, message: "Amber".into(), olo: true, boot: [0; 16] };
                let now = Now { time: 1_794_710_000_000_000, midnight: 1_794_700_800_000_000, day_end: 1_794_787_200_000_000, boot: None };
                let mut printer = Printer::new(Vec::new(), Query::from_text("since:all"), now, json, false);
                printer.lines.push(line);
                assert!(printer.write(1));
                printer.out
            };
            let (plain, json) = (report(false), report(true));
            assert_eq!(plain, b"Nov 14 15:21:00.007 olo-tracker[7] Warning: Amber\n");
            olo_kit::words::set("ja");
            olo_kit::clock::set_twenty_four_hour(true);
            assert_eq!(report(false), plain);
            assert_eq!(report(true), json);
        });
    }

    /// A test runner can inherit another test's language marker. Each
    /// log still needs its own clock, even when one runner runs both.
    #[test]
    fn an_inherited_language_marker_cannot_change_a_logs_time_zone() {
        use std::process::{Command, Stdio};
        const NEW_YORK: &str = "tests::days_the_clocks_change_on_begin_and_end_at_their_midnights";
        const UTC: &str = "tests::local_panels_print_keeps_the_same_bytes_after_a_language_change";
        let dir = crate::test_dir::new("log-clock-");
        let pid = std::process::id();
        for (marker, both) in [(format!("0/{NEW_YORK}"), false), (format!("{pid}/{UTC}"), false), (format!("{pid}/{NEW_YORK}"), true)] {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", NEW_YORK, "--nocapture"]);
            if both {
                cmd.arg(UTC);
            }
            let child = cmd
                .env_clear()
                .env("HOME", dir.path())
                .env("TMPDIR", dir.path())
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("OLO_TEST_LANGUAGE_CHILD", &marker)
                .env("TZ", "UTC")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut lines = Vec::new();
            let result = olo_kit::lint::follow(child, olo_kit::lint::HANG_GUARD, |line| lines.push(line.to_owned())).unwrap();
            let expected = if both { "test result: ok. 2 passed;" } else { "test result: ok. 1 passed;" };
            assert!(result.status.success() && lines.iter().any(|line| line.starts_with(expected)), "{marker}: {lines:?} {result:?}");
        }
    }

    #[test]
    fn a_type_in_a_log_message_is_legible_on_the_page() {
        let font = super::style::ui_font(super::FontWeight::NORMAL);
        for look in olo_theme::looks::THEMES {
            for mode in [olo_theme::ThemeMode::Light, olo_theme::ThemeMode::Dark] {
                let p = olo_theme::looks::palette(look.id, mode);
                let runs = super::highlighted("TemporaryFailure(5ms)", 0, &font, super::c(p.document_text), &p, &Default::default());
                let ink = super::rgba(runs[0].color);
                let ratio = olo_theme::contrast(ink, p.document_background);
                assert!(ratio >= 4.5, "{} {mode:?} type name reads at {ratio:.2} to 1", look.id);
            }
        }
    }

    #[test]
    fn local_panels_logs_keep_milliseconds_on_short_and_long_days() {
        crate::test_language::in_zone("de", "America/New_York", || {
            // New York, March 8 and November 1, 2026. The last minute
            // before midnight belongs to today even on a 25-hour day.
            let stamp = |then: u64, now: u64| super::model::display_time(then * 1_000_000u64 + 7_000u64, Some(olo_kit::when::local_day(now as i64)));
            olo_kit::clock::set_twenty_four_hour(false);
            assert_eq!(stamp(1_793_595_540, 1_793_505_600), "11:59:00.007 PM");
            assert_eq!(stamp(1_773_030_600, 1_772_946_000), "9. März, 12:30:00.007 AM");
            olo_kit::words::set("ja");
            assert_eq!(stamp(1_793_595_540, 1_793_595_600), "11月1日 午後11:59:00.007");
            let when = super::model::display_time(1_793_595_540_007_000, None);
            let detail = format!("{when} · olo-pool · Info\n\n12ms");
            // Starting the desktop theme here would also restore the
            // process's startup language halfway through this test.
            let p = super::Palette::light();
            let base = super::c(p.document_text);
            let font = super::style::ui_font(super::FontWeight::NORMAL);
            let runs = super::highlighted(&detail, when.len(), &font, base, &p, &Default::default());
            assert!(when.contains("午後11:59:00.007"));
            assert_eq!(runs[0].len, when.len(), "the entire timestamp uses the number colour");
            assert_ne!(runs[0].color, base);
            assert_eq!(runs[0].color, runs.last().unwrap().color);
            olo_kit::clock::set_twenty_four_hour(true);
            assert_eq!(stamp(1_793_595_540, 1_793_595_600), "11月1日 23:59:00.007");
            assert_eq!(super::model::display_time(1_793_595_540_007_000, None), "2026年11月1日 23:59:00.007");
        });
    }

    /// The days the clocks change, in New York: 8 March 2026 is 23 hours
    /// long and 1 November 25. Today begins at its own midnight, so
    /// `--since today` takes neither the day before's last hour nor
    /// leaves out its own first, and `--print` writes the clock alone for
    /// every time of the day and the date for every other. Midnight came
    /// an hour off (daylight time copied from now), and the day was 24
    /// hours long.
    #[test]
    fn days_the_clocks_change_on_begin_and_end_at_their_midnights() {
        use super::{Level, Line, Now, Printer, Query};
        crate::test_language::in_zone("en", "America/New_York", || {
            let s = 1_000_000u64;
            let (march, november) = (Now::at(1_772_978_400 * s), Now::at(1_793_545_200 * s));
            assert_eq!((march.midnight, march.day_end), (1_772_946_000 * s, 1_773_028_800 * s), "8 March, 10:00");
            assert_eq!((november.midnight, november.day_end), (1_793_505_600 * s, 1_793_595_600 * s), "1 November, 10:00");
            let today = Query::from_text("since:today");
            let line = |time: u64| Line { time: time * s, program: "olo-tracker".into(), pid: 7, level: Level::Warning, message: "Amber".into(), olo: true, boot: [0; 16] };
            let taken = |now: &Now, times: [u64; 2]| times.map(|t| today.in_time(&line(t), now));
            assert_eq!(taken(&march, [1_772_944_200, 1_772_946_000]), [false, true], "7 March 23:30, 8 March 00:00");
            assert_eq!(taken(&november, [1_793_503_800, 1_793_507_400]), [false, true], "31 October 23:30, 1 November 00:30");
            let printed = |now: Now, time: u64| {
                let mut printer = Printer::new(Vec::new(), Query::from_text("since:all"), now, false, false);
                printer.lines.push(line(time));
                assert!(printer.write(1));
                String::from_utf8(printer.out).unwrap()
            };
            assert_eq!(printed(november, 1_793_593_800), "23:30:00.000 olo-tracker[7] Warning: Amber\n", "1 November 23:30");
            assert_eq!(printed(march, 1_773_030_600), "Mar 9 00:30:00.000 olo-tracker[7] Warning: Amber\n", "9 March 00:30");
        });
    }

    /// `--print --follow` holds its newest line back for what continues
    /// it only while that line is no longer than `LONGEST`: past it, the
    /// line goes out whole, and what continues it after goes out as its
    /// own line. It grew for as long as a process wrote frames without a
    /// pause for a quiet look.
    #[test]
    fn the_newest_line_is_held_back_no_longer_than_longest() {
        use super::{Level, Line, Now, Printer, Query, Update, reader::LONGEST};
        let mut p = Printer::new(Vec::new(), Query::from_text("since:all program:all"), Now::get(), false, true);
        let line = Line { time: 1, program: "agent".into(), pid: 7, level: Level::Warning, message: "start".into(), olo: true, boot: [0; 16] };
        let half = "x".repeat(LONGEST / 2 + 1);
        assert!(p.take(Update::Lines { new: vec![line], more: Vec::new() }) && p.take(Update::Loaded));
        for _ in 0..2 {
            assert!(p.take(Update::Lines { new: Vec::new(), more: vec![(0, half.clone())] }));
        }
        let out = String::from_utf8(p.out.clone()).unwrap();
        assert!(out.ends_with(&format!("Warning: start\n{half}\n{half}\n")) && p.lines.is_empty(), "{} bytes out, {} lines held", out.len(), p.lines.len());
        assert!(p.take(Update::Lines { new: Vec::new(), more: vec![(0, "last".into())] }));
        assert!(String::from_utf8(p.out.clone()).unwrap().ends_with(&format!("{half}\nlast\n")), "what came after went out on its own");
    }

    /// `--print --follow`, as a script reads it from a pipe: what the
    /// journal held goes out as it is read, before the whole journal has
    /// been (it waited for all of it); the newest line waits for a look
    /// that finds nothing more, and has what continued it; `--since 10s` is
    /// a time. Read once, nothing goes out until all is read, each line
    /// whole. (BUG-13.)
    #[test]
    fn followed_lines_go_out_as_they_are_read() {
        use super::{Level, Line, Now, Printer, Query, Since, Update};
        let line = |time: u64, message: &str| Line { time, program: "olo-app-server".into(), pid: 7, level: Level::Warning, message: message.to_owned(), olo: true, boot: [0; 16] };
        let now = Now { time: 100_000_000, midnight: 0, day_end: 86_400_000_000, boot: None };
        let printer = |follow: bool| Printer::new(Vec::new(), Query::from_text("since:10s level:warning"), now, false, follow);
        let written = |p: &Printer<Vec<u8>>| String::from_utf8(p.out.clone()).unwrap().lines().map(|l| l.rsplit("Warning: ").next().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(Since::parse("10s"), Some(Since::Seconds(10)));

        let mut p = printer(true);
        // (The journal as it loads: one from before the ten seconds, two within.)
        assert!(p.take(Update::Lines { new: vec![line(80_000_000, "long ago"), line(95_000_000, "a frame dropped"), line(96_000_000, "a second")], more: Vec::new() }));
        assert_eq!(written(&p), ["a frame dropped"], "out before all is read, the newest held");
        assert!(p.take(Update::Loaded));
        assert_eq!(written(&p), ["a frame dropped"]);
        // (More of the newest line, then a look that finds nothing.)
        assert!(p.take(Update::Lines { new: Vec::new(), more: vec![(2, "    at render.rs:12".into())] }));
        assert!(p.take(Update::Lines { new: Vec::new(), more: Vec::new() }));
        assert_eq!(written(&p), ["a frame dropped", "a second", "    at render.rs:12"]);
        // (One written while it follows: out at the next quiet look.)
        assert!(p.take(Update::Lines { new: vec![line(101_000_000, "a third")], more: Vec::new() }));
        assert!(p.take(Update::Lines { new: Vec::new(), more: Vec::new() }));
        assert_eq!(written(&p).last().map(String::as_str), Some("a third"));
        assert!(p.lines.is_empty(), "what has gone out isn't kept");

        let mut once = printer(false);
        assert!(once.take(Update::Lines { new: vec![line(95_000_000, "a frame dropped")], more: Vec::new() }));
        assert!(once.take(Update::Lines { new: vec![line(96_000_000, "a second")], more: vec![(0, "    at render.rs:12".into())] }));
        assert_eq!(written(&once), Vec::<String>::new(), "read once: nothing until all is read");
        assert!(once.take(Update::Loaded));
        assert_eq!(written(&once), ["a frame dropped", "    at render.rs:12", "a second"]);
    }

    /// `--print --follow`: a continuation that comes once its line has
    /// gone out (a log file's last line, ended only when the file is
    /// replaced; a frame of a process that wrote a line before another
    /// did) is written still, as its own line, as it would have gone out
    /// with it, and in JSON with its line's time, program, pid and level,
    /// unless it has a word the query leaves out (`-tail`). A line only its
    /// words kept back is written whole once a continuation lets it
    /// through (`tail`), what follows as above. It was dropped; then it was
    /// written whatever the query left out; then a process's frame that
    /// came after another's line was dropped, and so was a line it let
    /// through.
    #[test]
    fn a_continuation_that_comes_after_its_line_went_out_is_written_still() {
        use super::{Level, Line, Now, Printer, Query, Update};
        let now = Now { time: 100_000_000, midnight: 0, day_end: 86_400_000_000, boot: None };
        let line = |pid: u32, time: u64, message: &str| Line { time, program: "agent-olo-chrome".into(), pid, level: Level::Warning, message: message.into(), olo: true, boot: [0; 16] };
        // What each query writes: in JSON each message and its process; as
        // text each line, a line's first after its process and level.
        type Case<'a> = (&'a str, &'a [(&'a str, u32)], &'a [&'a str]);
        let cases: [Case; 2] = [
            ("-tail", &[("one", 7), ("two", 8), ("#2 more", 7)], &["[7] Warning: one", "[8] Warning: two", "#2 more"]),
            ("tail", &[("one\n#1 tail", 7), ("#2 more", 7)], &["[7] Warning: one", "#1 tail", "#2 more"]),
        ];
        let mut wrong = Vec::new();
        for (search, want, text) in cases {
            for json in [false, true] {
                let mut p = Printer::new(Vec::new(), Query::from_text(&format!("since:all {search}")), now, json, true);
                assert!(p.take(Update::Lines { new: vec![line(7, 95_000_000, "one"), line(8, 96_000_000, "two")], more: Vec::new() }));
                assert!(p.take(Update::Loaded));
                assert!(p.take(Update::Lines { new: Vec::new(), more: Vec::new() }));
                assert!(p.take(Update::Lines { new: Vec::new(), more: vec![(0, "#1 tail".into())] }));
                assert!(p.take(Update::Lines { new: Vec::new(), more: vec![(0, "#2 more".into())] }));
                let out = String::from_utf8(p.out).unwrap();
                let right = if json {
                    let v: Vec<serde_json::Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
                    // (The first process's, each with its line's time, program and level.)
                    let firsts: Vec<_> = v.iter().filter(|o| o["pid"] == 7).map(|o| (&o["time"], &o["program"], &o["level"])).collect();
                    v.len() == want.len() && v.iter().zip(want).all(|(o, (m, pid))| o["message"] == *m && o["pid"] == *pid) && firsts.windows(2).all(|w| w[0] == w[1])
                } else {
                    let out: Vec<&str> = out.lines().collect();
                    out.len() == text.len() && out.iter().zip(text).all(|(o, t)| if t.starts_with('[') { o.ends_with(&format!(" agent-olo-chrome{t}")) } else { o == t })
                };
                if !right {
                    wrong.push(format!("{search}, JSON {json}: {out}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// `--print --follow --find`: a line only its words keep back is kept
    /// within bounds while frames come for it. A thousand frames, then one
    /// with the word: the line written whole, every frame in it, though
    /// that frame takes it past `LONGEST`. A word the search leaves out,
    /// or frames past `LONGEST`: the line let go of, nothing more of it
    /// kept, nor written once the word comes. Lines kept back by twenty
    /// other processes, of a million bytes each: no more than `WITHHELD`
    /// kept, the longest let go of first, so the first line still comes.
    /// A line written keeps no message. Such a line was kept, and matched
    /// again whole at each frame, for ever.
    #[test]
    fn a_line_its_words_keep_back_is_kept_within_bounds() {
        use super::{Level, Line, Now, Printer, Query, Update, WITHHELD, reader::LONGEST};
        let now = Now { time: 100_000_000, midnight: 0, day_end: 86_400_000_000, boot: None };
        let line = |pid: u32, message: String| Line { time: 95_000_000, program: "agent-olo-chrome".into(), pid, level: Level::Warning, message, olo: true, boot: [0; 16] };
        // (Following, its line "start" gone out unwritten.)
        let started = || {
            let mut p = Printer::new(Vec::new(), Query::from_text("since:all needle -never"), now, false, true);
            assert!(p.take(Update::Lines { new: vec![line(7, "start".into())], more: Vec::new() }));
            assert!(p.take(Update::Loaded));
            assert!(p.take(Update::Lines { new: Vec::new(), more: Vec::new() }));
            p
        };
        // (Each in a look of its own; the most held of lines kept back.)
        let more = |p: &mut Printer<Vec<u8>>, texts: Vec<String>| {
            texts.into_iter().fold(0, |most, t| {
                assert!(p.take(Update::Lines { new: Vec::new(), more: vec![(0, t)] }));
                most.max(p.recent.held())
            })
        };
        let frames = |n: usize, long: usize| (0..n).map(|k| format!("  frame {k}{}", ".".repeat(long))).collect::<Vec<_>>();
        let mut wrong = Vec::new();

        let mut p = started();
        more(&mut p, frames(1000, 0));
        more(&mut p, vec!["  a needle".into()]);
        let out = String::from_utf8(p.out.clone()).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        if !(lines.len() == 1002 && lines[0].ends_with("[7] Warning: start") && lines[1000] == "  frame 999" && lines[1001] == "  a needle" && p.recent.held() == 0) {
            wrong.push(format!("the word after 1000 frames: {} lines, the last {:?}, {} bytes held", lines.len(), lines.last(), p.recent.held()));
        }
        let mut p = started();
        more(&mut p, frames(1000, 1000));
        more(&mut p, vec![format!("  a needle{}", ".".repeat(64 << 10))]);
        let out = String::from_utf8(p.out.clone()).unwrap();
        if !(out.lines().count() == 1002 && out.len() > LONGEST && p.recent.held() == 0) {
            wrong.push(format!("the word past LONGEST: {} lines, {} bytes written, {} held", out.lines().count(), out.len(), p.recent.held()));
        }
        for (case, before) in [("a word left out", vec!["  never".to_owned()]), ("frames past LONGEST", frames(1100, 1000))] {
            let mut p = started();
            let most = more(&mut p, before);
            more(&mut p, vec!["  a needle".into()]);
            if !(p.out.is_empty() && p.recent.held() == 0 && most <= LONGEST) {
                wrong.push(format!("{case}: {} bytes written, {} held, {most} at most", p.out.len(), p.recent.held()));
            }
        }
        let mut p = started();
        assert!(p.take(Update::Lines { new: (101..=120).map(|pid| line(pid, ".".repeat(1_000_000))).collect(), more: Vec::new() }));
        assert!(p.take(Update::Lines { new: Vec::new(), more: Vec::new() }));
        let held = p.recent.held();
        more(&mut p, vec!["  a needle".into()]);
        let out = String::from_utf8(p.out.clone()).unwrap();
        if !(held <= WITHHELD && out.lines().count() == 2 && out.ends_with("start\n  a needle\n")) {
            wrong.push(format!("twenty more of a million bytes: {held} held, written {:?}", out.lines().map(|l| l.len()).collect::<Vec<_>>()));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// `--print --follow --file LOG` of a line with no line break, given in
    /// pieces of `LONGEST`, each starting with a space: each piece goes
    /// out as a line of its own, the newest held as ever, none taken for a
    /// frame of the piece before. A line of `LONGEST` exactly, given as a
    /// piece, still takes the frame after its line break (`--print
    /// --file`). The pieces were joined into one line, which waited for a
    /// look that found nothing more; then the frame came as a line.
    #[test]
    fn a_line_cut_in_pieces_goes_out_a_piece_at_a_time() {
        use super::reader::{self, LONGEST};
        use super::{Now, Printer, Query, Update};
        let dir = tempfile::tempdir().unwrap();
        let pieces = format!(" {}", ".".repeat(LONGEST - 1)).repeat(3);
        let exact = format!("head{}\n  needle\n", ".".repeat(LONGEST - 4));
        let mut wrong = Vec::new();
        for (case, text, follow) in [("pieces starting with a space", pieces, true), ("a frame after a line of LONGEST", exact, false)] {
            let path = dir.path().join(format!("agent-olo-chrome-{follow}.log"));
            std::fs::write(&path, text).unwrap();
            let mut p = Printer::new(Vec::new(), Query::from_text("since:all program:all"), Now::get(), false, follow);
            // (Up to the end of what is there.)
            reader::run_file(&path, follow, reader::Wake::default(), &mut |u| {
                let loaded = matches!(u, Update::Loaded);
                p.take(u) && !loaded
            });
            let out = String::from_utf8(p.out).unwrap();
            let lines: Vec<&str> = out.lines().collect();
            let right = if follow { lines.len() == 2 && lines.iter().all(|l| l.len() > LONGEST - 1) } else { lines.len() == 2 && lines[0].contains(": head.") && lines[1] == "  needle" };
            if !right {
                wrong.push(format!("{case}: {:?}", lines.iter().map(|l| if l.len() > 60 { format!("{}… ({} bytes)", &l[..40], l.len()) } else { l.to_string() }).collect::<Vec<_>>()));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// `--print --follow` of the journal: a frame of the 4096th process
    /// to write, after a line of process 0 (which the journal never
    /// continues) and one of a 4097th process, is joined to its line by
    /// the journal ([`super::model::Builder`]) and written. It was dropped,
    /// process 0 counted with the others.
    #[test]
    fn a_continuation_after_4096_processes_still_comes() {
        use super::journal::{Entry, Field};
        use super::model::{Builder, Built};
        use super::{Now, Printer, Query, Update};
        let entry = |pid: u32, message: &str| Entry {
            realtime: 1_000_000 + u64::from(pid),
            fields: vec![(Field::Message, message.into()), (Field::Pid, pid.to_string().into()), (Field::Comm, "agent".into()), (Field::Priority, "6".into())],
            ..Default::default()
        };
        let mut builder = Builder::default();
        let mut p = Printer::new(Vec::new(), Query::from_text("since:all program:all"), Now::get(), false, true);
        for e in (0..=4097).map(|pid| entry(pid, &format!("line {pid}"))).chain([entry(4096, "    frame")]) {
            let update = match builder.add(&e) {
                Some(Built::New(l)) => Update::Lines { new: vec![l], more: Vec::new() },
                Some(Built::Continues { index, text }) => Update::Lines { new: Vec::new(), more: vec![(index, text)] },
                None => continue,
            };
            assert!(p.take(update));
            // (Each looked at by itself, process 4097's line written.)
            assert!(p.take(Update::Lines { new: Vec::new(), more: Vec::new() }));
        }
        let out = String::from_utf8(p.out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.len() == 4099 && lines[4097].ends_with("agent[4097] Info: line 4097") && lines[4098] == "    frame", "{:?}", &lines[lines.len().saturating_sub(3)..]);
    }

    /// `olo-logs --print --file LOG`, read once: every line, the last too
    /// though no line break ends it, each on a line of its own, its
    /// program's name on one line though the file's holds a line break.
    /// The last line was dropped, and a name's line break wrote a line of
    /// its own.
    #[test]
    fn a_log_printed_once_gives_every_line_each_on_one_line() {
        use super::{Now, Printer, Query, reader};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent\nINFO forged.log");
        std::fs::write(&path, "one\nlast").unwrap();
        let mut p = Printer::new(Vec::new(), Query::from_text("since:all program:all"), Now::get(), false, false);
        reader::run_file(&path, false, reader::Wake::default(), &mut |u| p.take(u));
        let out = String::from_utf8(p.out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.len() == 2 && lines[0].ends_with(" agent INFO forged Info: one") && lines[1].ends_with(" agent INFO forged Info: last"), "{out}");
    }

    /// `olo-logs --print --file LOG` reads a log whose name isn't UTF-8,
    /// by its bytes, and fails on one by that name that isn't there; a
    /// `--file` with no name after it is refused. The arguments were read
    /// as text first, and the program panicked; a `--file` with nothing
    /// after it read the journal instead.
    #[test]
    fn print_takes_its_log_as_named() {
        use std::os::unix::ffi::OsStringExt as _;
        let dir = tempfile::tempdir().unwrap();
        let name = |n: &[u8]| std::ffi::OsString::from_vec([dir.path().as_os_str().as_encoded_bytes(), b"/", n].concat());
        std::fs::write(name(b"agent-\xff.log"), "").unwrap();
        let print = |file: std::ffi::OsString| super::print(&["--print".into(), "--file".into(), file]);
        assert_eq!(print(name(b"agent-\xff.log")), 0);
        assert_eq!(print(name(b"agent-\xfe.log")), 1);
        // (Narrowed, so code that read the journal instead reads a second
        // of it and writes nothing.)
        let unnamed = |args: &[&str]| {
            let narrowed = ["--print", "--since", "1s", "--program", "olo-logs-test-none"];
            super::print(&narrowed.iter().chain(args).map(std::ffi::OsString::from).collect::<Vec<_>>())
        };
        assert_eq!(unnamed(&["--file"]), 2, "a --file with no name");
        assert_eq!(unnamed(&["--file", "a.log", "--file"]), 2, "another --file with no name");
    }

    /// What's written, sent a line at a time.
    struct Sent(std::sync::mpsc::Sender<String>, Vec<u8>);

    impl std::io::Write for Sent {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.1.extend_from_slice(bytes);
            while let Some(n) = self.1.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.1.drain(..=n).collect();
                self.0.send(String::from_utf8_lossy(&line[..n]).into_owned()).map_err(|_| std::io::ErrorKind::BrokenPipe)?;
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// `olo-logs --print --follow --file app.log`, run in the log's
    /// folder, follows the link `app.log` pointed at another file, and
    /// that file moved away and made again (logrotate's), each as it
    /// happens. The name was followed as given, relative, and the watch
    /// had no folder of it to watch: neither was heard. Run alone, in a
    /// process of its own, whose folder it changes.
    #[test]
    fn print_follows_a_link_named_from_the_folder_it_runs_in() {
        let Some(dir) = run_alone(("a.log", "from a\n"), &[]) else { return };
        std::env::set_current_dir(&dir).unwrap();
        std::fs::write("b.log", "from b\n").unwrap();
        std::os::unix::fs::symlink("a.log", "app.log").unwrap();
        let (tx, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let args = ["--print", "--follow", "--file", "app.log"].map(std::ffi::OsString::from);
            super::print_with(&args, Sent(tx, Vec::new()), super::reader::Wake::heard_only());
        });
        // Whether a line ending so is written, within the hang guard.
        let heard = |text: &str| {
            let given_up = std::time::Instant::now() + std::time::Duration::from_secs(75);
            while let Ok(line) = said.recv_timeout(given_up.saturating_duration_since(std::time::Instant::now())) {
                if line.ends_with(text) {
                    return true;
                }
            }
            false
        };
        assert!(heard("from a"), "the file it names");
        std::os::unix::fs::symlink("b.log", "app.log.new").unwrap();
        std::fs::rename("app.log.new", "app.log").unwrap();
        assert!(heard("from b"), "the link pointed at another file");
        std::fs::rename("b.log", "b.log.1").unwrap();
        std::fs::write("b.log", "fresh\n").unwrap();
        assert!(heard("fresh"), "that file moved away and made again");
    }

    /// `olo-logs --print --file LOG` whose read fails (EIO, as
    /// `/proc/self/mem` gives where nothing is mapped) fails, with exit
    /// status 1. The failure was read as the file's end, and a script was
    /// told all of it was there.
    #[test]
    fn print_fails_on_a_log_that_cant_be_read() {
        assert_eq!(super::print(&["--print", "--file", "/proc/self/mem"].map(std::ffi::OsString::from)), 1);
    }

    /// `olo-logs --print --follow --json --file LOG`, through the reader:
    /// a log's last line, not yet ended, comes once the log is replaced
    /// whole, after the line it continues went out at a quiet look, and
    /// before the new file's line. It was dropped.
    #[test]
    fn a_followed_log_files_last_line_comes_when_it_is_replaced() {
        use super::{Now, Printer, Query, reader};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-olo-chrome.log");
        std::fs::write(&path, "one\n#1 tail").unwrap();
        let fresh = dir.path().join("fresh.log");
        let messages =
            |out: &[u8]| -> Vec<String> { String::from_utf8_lossy(out).lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["message"].as_str().unwrap().to_owned()).collect() };
        let (done, finished) = std::sync::mpsc::channel();
        // (Past the hang guard, the reader ends at its next update.)
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let mut p = Printer::new(Vec::new(), Query::from_text("since:all program:all"), Now::get(), true, true);
            let mut replaced = false;
            reader::run_file(&path, true, reader::Wake::default(), &mut |u| {
                let more = p.take(u);
                let said = messages(&p.out);
                if !replaced && said == ["one"] {
                    std::fs::write(&fresh, "fresh\n").unwrap();
                    std::fs::rename(&fresh, &path).unwrap();
                    replaced = true;
                }
                more && !said.iter().any(|m| m == "fresh") && !stopped.load(std::sync::atomic::Ordering::Relaxed)
            });
            let _ = done.send(messages(&p.out));
        });
        let said = finished.recv_timeout(std::time::Duration::from_secs(75)).ok();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(said, Some(["one", "#1 tail", "fresh"].map(String::from).to_vec()));
    }

    #[test]
    #[ignore = "reads this machine's journal"]
    fn every_real_line_highlights() {
        let mut n = 0;
        super::reader::run(false, None, super::reader::Wake::default(), &mut |u| {
            if let super::Update::Lines { new, more } = u {
                for l in &new {
                    let s = super::highlight::spans(&l.message);
                    assert_eq!(s.last().map_or(0, |(r, _)| r.end), l.message.len());
                    n += 1;
                }
                for (_, t) in &more {
                    super::highlight::spans(t);
                }
            }
            true
        });
        assert!(n > 0);
    }

    #[test]
    fn iso_times() {
        assert_eq!(super::iso_time(1_793_085_657_797_247), "2026-10-27T07:20:57.797Z");
    }

    /// Its commands are taken; a menu's label, an unknown command or an
    /// empty one isn't, so `invoke` looks a label up and refuses the
    /// rest rather than saying it did them.
    #[test]
    fn only_its_commands_are_taken() {
        use super::Command;
        for c in ["copy", "select-all", "find", "live", "context", "back", "only-program", "end", "journal", "open-file", "close", "quit"] {
            assert!(Command::parse(c).is_some(), "{c}");
        }
        assert_eq!(Command::parse("file:/var/tmp/screens/qa.log"), Some(Command::File("/var/tmp/screens/qa.log".into())));
        for c in ["Live", "qa-no-such-menu", "", "file:", "about"] {
            assert_eq!(Command::parse(c), None, "{c:?}");
        }
    }

    /// A log file is read whole, then followed as it grows.
    #[test]
    fn reads_and_follows_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-olo-chrome.log");
        std::fs::write(&path, "2026-10-30T10:00:00Z  INFO olo: one\npanicked at src/main.rs:3\n    a backtrace line\n").unwrap();
        let mut lines: Vec<super::Line> = Vec::new();
        let mut appended = false;
        super::reader::run_file(&path, true, super::reader::Wake::default(), &mut |u| match u {
            super::Update::Lines { new, more } => {
                for (i, t) in more {
                    lines[i].message.push('\n');
                    lines[i].message.push_str(&t);
                }
                lines.extend(new);
                // Stop once the appended line has come.
                lines.len() < 3
            }
            super::Update::Loaded => {
                assert_eq!(lines.len(), 2);
                assert!(lines[1].message.ends_with("a backtrace line"));
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
                f.write_all(b"two\n").unwrap();
                appended = true;
                true
            }
            super::Update::Failed(why) => panic!("{why}"),
        });
        assert!(appended);
        assert_eq!(&*lines[0].program, "agent-olo-chrome");
        assert_eq!((lines[1].level, lines[2].message.as_str()), (super::Level::Error, "two"));
    }

    /// The window keeps up with its lines and with the day, each case in a
    /// window of its own, run alone in a process of its own:
    /// - a log opened by a link (`app.log`, named as the command line
    ///   names it) is followed to the file the link is pointed at next;
    ///   made canonical, the window stayed on the first;
    /// - left on Today since yesterday, it shows today's lines alone, and
    ///   counts today's programs, at its tick and at a line from today
    ///   (after a computer slept through midnight); it stayed on
    ///   yesterday;
    /// - left on Today since yesterday, a word typed before its timer or a
    ///   line counts today's programs; it kept yesterday's;
    /// - a change of time replaced by more words before it was done still
    ///   counts the programs of that time; they were left out;
    /// - a change of time, a line read while it went on, then the time
    ///   before again counts that time's programs; the line was counted by
    ///   the other time's test, and the counts kept;
    /// - Last 10 Minutes moving on keeps every row selected, its anchor
    ///   and its cursor, these too where they aren't selected; it kept
    ///   only the first, and the anchor and cursor only on rows selected;
    ///   words that take a row away move those below up;
    /// - Select All turns on Copy and Show in Context and shows the first
    ///   line in the pane under the list, and the Program menu counts a
    ///   program's every line; both stayed as they were;
    /// - in a window too short for the pane under the list, the pane is
    ///   made when it shows, the line selected whole with what it gained,
    ///   not each time the line grows;
    /// - all of 4,098 lines selected and words that move every row, a row
    ///   Command-clicked off while the filter carries the selection over
    ///   is left out, the carrying begun again a slice at a time; it was
    ///   all done again at the end, at once, on the window's thread;
    /// - a line whose more text takes it out of a filter under way, before
    ///   the 1,024 rows it has carried the selection over to, moves those
    ///   rows, and the lines selected stay selected; the row after each
    ///   was selected;
    /// - a line selected that the filter didn't have, brought into its
    ///   rows by more text right after those it has carried the selection
    ///   over to, stays selected; it was let go of;
    /// - a log written to while a filter carries over 4,097 lines selected
    ///   (after each slice of rows carried or set, its last line taken out
    ///   by more text, and a line more) doesn't keep the filter from
    ///   ending, and the lines stay selected; it began again each time,
    ///   and never ended.
    #[test]
    fn the_window_keeps_up_with_its_lines_and_the_day() {
        use super::{Cx, Level, Line, Logs, Msg, Now, Update, View as _, WindowHandle};
        use std::{sync::atomic::Ordering::SeqCst, time::Duration};
        const GUARD: Duration = Duration::from_secs(75);
        const HOUR: u64 = 3_600_000_000;
        let Some(dir) = run_alone(("agent.log", ""), &[]) else { return };
        let _lint = olo_kit::lint::Lint::new();
        let log = dir.join("agent.log");
        let real = Now::get();
        let boot = real.boot.expect("this boot's id");
        let line = move |program: &str, time: u64, boot: [u8; 16], message: &str| Line { time, program: program.into(), pid: 0, level: Level::Warning, message: message.into(), olo: true, boot };
        let open = |search: &str, height: f32, source: std::path::PathBuf| {
            let settings = super::Settings { search: search.into(), ..super::Settings::default() };
            olo_kit::open_window(super::WindowOptions::new("Logs", 1100.0, height), move |cx| Logs::new(settings, Some(source), cx))
        };
        // What `f` makes of the window; None past the hang guard.
        fn get<T: Send + 'static>(window: &WindowHandle<Logs>, f: impl FnOnce(&mut Logs, &mut Cx<Logs>) -> T + Send + 'static) -> Option<T> {
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |logs, cx| {
                let _ = tx.send(f(logs, cx));
            });
            rx.recv_timeout(GUARD).ok()
        }
        // Asks the window `f` until it says true; false past the hang guard.
        fn until(window: &WindowHandle<Logs>, f: fn(&mut Logs, &mut Cx<Logs>) -> bool) -> bool {
            let given_up = std::time::Instant::now() + GUARD;
            while std::time::Instant::now() < given_up {
                if get(window, f) == Some(true) {
                    return true;
                }
                std::thread::yield_now();
            }
            false
        }
        // The Program menu's programs and their counts.
        fn programs(logs: &mut Logs, cx: &mut Cx<Logs>) -> Vec<(String, usize)> {
            logs.facets(cx)[0].values.iter().filter_map(|v| Some((v.value.clone(), v.count?))).collect()
        }
        let read = |logs: &mut Logs, cx: &mut Cx<Logs>, new: Vec<Line>, more: Vec<(usize, String)>| {
            let generation = logs.generation.load(SeqCst);
            logs.message(Msg::Read(generation, Update::Lines { new, more }), cx);
        };
        let mut wrong = Vec::new();

        // A link pointed at another file.
        let (a, b, link) = (dir.join("current-a.log"), dir.join("current-b.log"), dir.join("app.log"));
        std::fs::write(&a, "from a\n").unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let (_, named) = super::window_args(&["app.log"], Some(&dir));
        let window = open("since:all program:all", 520.0, named.clone().expect("a log named"));
        if until(&window, |logs, _| logs.lines.iter().any(|l| l.message == "from a")) {
            std::fs::write(&b, "from b\n").unwrap();
            std::os::unix::fs::symlink(&b, dir.join("app.log.new")).unwrap();
            std::fs::rename(dir.join("app.log.new"), &link).unwrap();
            if !until(&window, |logs, _| logs.lines.iter().any(|l| l.message == "from b")) {
                wrong.push(format!("a link pointed at another file, named {named:?}: the window stayed on the first"));
            }
        } else {
            wrong.push(format!("a link, named {named:?}: its file's line never came"));
        }
        window.close();

        // Today, the window's day yesterday: its timer, a line of today,
        // then a word typed.
        let yesterday = Now::at(real.midnight - 2 * HOUR);
        for by in ["its timer", "a line of today", "a word"] {
            let by_line = by == "a line of today";
            let window = open("since:today program:all", 520.0, log.clone());
            let before = get(&window, move |logs, cx| {
                // (As if chosen yesterday, its programs counted then.)
                logs.now = yesterday;
                logs.programs_since = Some(super::programs_key(super::Since::Today, &yesterday));
                read(logs, cx, vec![line("yday", real.midnight - HOUR, boot, "late"), line("yday", real.midnight - HOUR / 2, boot, "later")], Vec::new());
                let before = logs.view.len();
                if by_line {
                    read(logs, cx, vec![line("tday", real.time, boot, "now")], Vec::new());
                } else if by == "a word" {
                    logs.set_search("since:today program:all late".into(), cx);
                    logs.query_changed(cx);
                } else {
                    let end = logs.now.day_end;
                    logs.message(Msg::Midnight(end), cx);
                }
                before
            });
            let after = until(&window, |logs, _| logs.filter.is_none())
                .then(|| get(&window, |logs, cx| (logs.view.iter().map(|&i| logs.lines[i].message.clone()).collect::<Vec<_>>(), programs(logs, cx))))
                .flatten();
            let today: Vec<String> = if by_line { vec!["now".into()] } else { Vec::new() };
            let counted: Vec<(String, usize)> = if by_line { vec![("tday".into(), 1)] } else { Vec::new() };
            if before != Some(2) || after != Some((today, counted)) {
                wrong.push(format!("Today since yesterday, {by}: rows before {before:?}, then rows and programs {after:?}"));
            }
            window.close();
        }

        // A change of time, then words before it was done.
        let window = open("since:boot program:all", 520.0, log.clone());
        let before = get(&window, move |logs, cx| {
            read(logs, cx, vec![line("old", 1, [9; 16], "before"), line("new", 2, boot, "since")], Vec::new());
            let before = programs(logs, cx);
            for search in ["since:all program:all", "since:all program:all since"] {
                logs.set_search(search.into(), cx);
                logs.query_changed(cx);
            }
            before
        });
        let after = until(&window, |logs, _| logs.filter.is_none()).then(|| get(&window, programs)).flatten();
        let all = vec![("new".to_owned(), 1), ("old".to_owned(), 1)];
        if before != Some(vec![("new".to_owned(), 1)]) || after != Some(all) {
            wrong.push(format!("since:boot, then since:all and a word: programs {before:?}, then {after:?}"));
        }
        window.close();

        // A change of time, a line of an earlier boot read while it went
        // on, then the time before again.
        for (first, then) in ["since:boot", "since:all"].into_iter().zip(["since:all", "since:boot"]) {
            let window = open(&format!("{first} program:all"), 520.0, log.clone());
            // (Chosen, its programs counted for that time.)
            let ready = get(&window, |logs, cx| logs.query_changed(cx)).is_some() && until(&window, |logs, _| logs.filter.is_none());
            let after = get(&window, move |logs, cx| {
                read(logs, cx, vec![line("new", 2, boot, "since")], Vec::new());
                logs.set_search(format!("{then} program:all"), cx);
                logs.query_changed(cx);
                read(logs, cx, vec![line("old", 1, [9; 16], "before")], Vec::new());
                logs.set_search(format!("{first} program:all"), cx);
                logs.query_changed(cx);
            });
            let after = (ready && after.is_some() && until(&window, |logs, _| logs.filter.is_none())).then(|| get(&window, programs)).flatten();
            let counted: Vec<(String, usize)> = if first == "since:all" { vec![("new".into(), 1), ("old".into(), 1)] } else { vec![("new".into(), 1)] };
            if after != Some(counted) {
                wrong.push(format!("{first}, then {then} and a line of an earlier boot, then {first}: programs {after:?}"));
            }
            window.close();
        }

        // Last 10 Minutes moving on: rows 0 and 2 selected; row 0, and row
        // 2 Command-clicked on and off (the anchor and cursor, not
        // selected); then words that take a row away, rows 1 and 3
        // selected, and rows 0 and 3.
        type Rows = (Vec<usize>, Option<usize>, Option<usize>, Option<usize>);
        // (What's selected, words added, the selection made, what's
        // selected after.)
        type Case = (&'static str, &'static str, fn(&mut olo_kit_base::list::ListState), Rows);
        let cases: [Case; 4] = [
            ("rows 0 and 2", "", |state| (state.selected, state.anchor, state.cursor) = ([0, 2].into(), Some(0), Some(2)), (vec![0, 2], Some(0), Some(2), Some(0))),
            (
                "row 0, row 2 Command-clicked twice",
                "",
                |state| {
                    let command = olo_kit_base::list::Mods { command: true, shift: false };
                    state.select(0);
                    state.click(2, command);
                    state.click(2, command);
                },
                (vec![0], Some(2), Some(2), Some(0)),
            ),
            ("rows 1 and 3, then -one", " -one", |state| (state.selected, state.anchor, state.cursor) = ([1, 3].into(), Some(1), Some(3)), (vec![0, 2], Some(0), Some(2), Some(1))),
            ("rows 0 and 3, then -four", " -four", |state| (state.selected, state.anchor, state.cursor) = ([0, 3].into(), Some(0), Some(3)), (vec![0], Some(0), Some(0), Some(0))),
        ];
        for (what, words, select, rows) in cases {
            let window = open("since:10m program:all", 520.0, log.clone());
            get(&window, move |logs, cx| {
                read(logs, cx, ["one", "two", "three", "four"].map(|m| line("agent", real.time, boot, m)).to_vec(), Vec::new());
                select(&mut logs.list.state_mut());
                logs.message(Msg::Selected, cx);
                if words.is_empty() {
                    let tick = logs.ticks;
                    logs.message(Msg::Tick(tick), cx);
                } else {
                    logs.set_search(format!("since:10m program:all{words}"), cx);
                    logs.query_changed(cx);
                }
            });
            let after = until(&window, |logs, _| logs.filter.is_none())
                .then(|| get(&window, |logs, _| (logs.list.state().selected.iter().copied().collect::<Vec<_>>(), logs.list.state().anchor, logs.list.state().cursor, logs.selected)))
                .flatten();
            if after != Some(rows) {
                wrong.push(format!("Last 10 Minutes moving on, {what} selected: rows, anchor, cursor and line {after:?}"));
            }
            window.close();
        }

        // Select All, and a fourth line of a program counted three times.
        let window = open("since:all program:all", 520.0, log.clone());
        let got = get(&window, move |logs, cx| {
            read(logs, cx, ["one", "two", "three"].map(|m| line("agent", 1, boot, m)).to_vec(), Vec::new());
            let counted = programs(logs, cx);
            logs.message(Msg::Command("select-all".into()), cx);
            let on: Vec<&str> = logs
                .menus(cx)
                .iter()
                .flat_map(|m| m.items.iter())
                .filter_map(|item| match item {
                    olo_kit::menu::MenuItem::Action(a) if a.enabled && ["copy", "context"].contains(&a.command.as_ref()) => Some(if a.command.as_ref() == "copy" { "copy" } else { "context" }),
                    _ => None,
                })
                .collect();
            let chosen = (logs.selected, logs.detail.read(cx).text().ends_with("\n\none"), on);
            read(logs, cx, vec![line("agent", 1, boot, "four")], Vec::new());
            (counted, chosen, programs(logs, cx))
        });
        let agent = |n: usize| vec![("agent".to_owned(), n)];
        if got != Some((agent(3), (Some(0), true, vec!["copy", "context"]), agent(4))) {
            wrong.push(format!("Select All, then a fourth line: programs, then the line, pane and commands, then programs {got:?}"));
        }
        window.close();

        // The pane under the list, hidden, then shown.
        let window = open("since:all program:all", 400.0, log.clone());
        let hidden = get(&window, move |logs, cx| {
            read(logs, cx, ["one", "two"].map(|m| line("agent", 1, boot, m)).to_vec(), Vec::new());
            logs.list.state_mut().select(1);
            logs.message(Msg::Selected, cx);
            for more in ["#1 a", "#1 b", "#1 c"] {
                read(logs, cx, Vec::new(), vec![(1, more.into())]);
            }
            (f32::from(cx.viewport_size().height), logs.detail.read(cx).text().to_owned())
        });
        get(&window, |_, cx| cx.resize_window(olo_kit::size(super::px(1100.0), super::px(520.0))));
        let shown = until(&window, |logs, cx| f32::from(cx.viewport_size().height) >= super::DETAIL_ROOM && logs.detail.read(cx).text().ends_with("\n\ntwo\n#1 a\n#1 b\n#1 c"));
        if hidden != Some((400.0, String::new())) || !shown {
            wrong.push(format!("the pane under the list, 400 points tall: {hidden:?}; made when it shows: {shown}"));
        }
        window.close();

        // Select All, then a word that takes the first line away, so that
        // every row moves; a row Command-clicked off once the filter is
        // carrying the selection over. (Slices of one step: the lines in
        // two, then 1,024 rows.)
        let window = open("since:all program:all", 520.0, log.clone());
        let got = get(&window, move |logs, cx| {
            let lines = std::iter::once("first".to_owned()).chain((1..4098).map(|n| format!("line {n}")));
            read(logs, cx, lines.map(|m| line("agent", 1, boot, &m)).collect(), Vec::new());
            logs.message(Msg::Command("select-all".into()), cx);
            logs.slice = Duration::ZERO;
            logs.set_search("since:all program:all -first".into(), cx);
            logs.query_changed(cx);
            for _ in 0..3 {
                let n = logs.filters;
                logs.message(Msg::FilterOn(n), cx);
            }
            logs.list.state_mut().click(2, olo_kit_base::list::Mods { command: true, shift: false });
            logs.message(Msg::Selected, cx);
        });
        let after = (got.is_some() && until(&window, |logs, _| logs.filter.is_none()))
            .then(|| {
                get(&window, |logs, _| {
                    let state = logs.list.state();
                    (state.selected.len(), state.selected.contains(&1), state.selected.last().copied(), state.anchor, state.cursor, logs.selected)
                })
            })
            .flatten();
        if after != Some((4096, false, Some(4096), Some(1), Some(1), Some(1))) {
            wrong.push(format!("all selected, words moving every row, a row Command-clicked off: rows, row 1 in them, the last, anchor, cursor and line {after:?}"));
        }
        window.close();

        // A line's more text taking it out of a filter under way, before
        // the rows it has carried the selection over to: a line the list
        // didn't show, then 1,024 lines selected. (Slices of one step: the
        // lines, then the rows.)
        let window = open("since:all program:all chosen", 520.0, log.clone());
        let got = get(&window, move |logs, cx| {
            let lines = std::iter::once("a".to_owned()).chain((0..1024).map(|n| format!("chosen {n}")));
            read(logs, cx, lines.map(|m| line("agent", 1, boot, &m)).collect(), Vec::new());
            logs.message(Msg::Command("select-all".into()), cx);
            logs.slice = Duration::ZERO;
            logs.set_search("since:all program:all -omit".into(), cx);
            logs.query_changed(cx);
            for _ in 0..2 {
                let n = logs.filters;
                logs.message(Msg::FilterOn(n), cx);
            }
            let carried = logs.filter.as_ref().and_then(|f| f.merge.as_ref()).map(|m| m.rows.len());
            read(logs, cx, Vec::new(), vec![(0, "omit".into())]);
            carried
        });
        let after =
            (got.is_some() && until(&window, |logs, _| logs.filter.is_none())).then(|| get(&window, |logs, _| (logs.list.state().selected.iter().copied().eq(0..1024), logs.selected))).flatten();
        if got != Some(Some(1024)) || after != Some((true, Some(1))) {
            wrong.push(format!("a line taken out of a filter under way, before the rows carried over: rows carried {got:?}; rows 0 to 1023, and line {after:?}"));
        }
        window.close();

        // A line selected and looked for in a filter under way, not found,
        // then brought into its rows by more text, right after those found.
        let window = open("since:all program:all chosen", 520.0, log.clone());
        let got = get(&window, move |logs, cx| {
            read(logs, cx, ["chosen keep", "chosen"].map(|m| line("agent", 1, boot, m)).to_vec(), Vec::new());
            logs.message(Msg::Command("select-all".into()), cx);
            logs.slice = Duration::ZERO;
            logs.set_search("since:all program:all keep".into(), cx);
            logs.query_changed(cx);
            for _ in 0..2 {
                let n = logs.filters;
                logs.message(Msg::FilterOn(n), cx);
            }
            let set = logs.filter.as_ref().and_then(|f| f.merge.as_ref()).map(|m| m.set.len());
            read(logs, cx, Vec::new(), vec![(1, "keep".into())]);
            set
        });
        let after = (got.is_some() && until(&window, |logs, _| logs.filter.is_none())).then(|| get(&window, |logs, _| logs.list.state().selected.iter().copied().collect::<Vec<_>>())).flatten();
        if got != Some(Some(1)) || after != Some(vec![0, 1]) {
            wrong.push(format!("a line selected brought into a filter under way after the rows carried over: rows set {got:?}, rows {after:?}"));
        }
        window.close();

        // A log written to while a filter carries a large selection over:
        // after each slice that carried rows or set them, the last line
        // gains a word that takes it out, and a line comes. (Slices of one
        // step; the filter ends within 64.)
        let window = open("since:all program:all", 520.0, log.clone());
        let got = get(&window, move |logs, cx| {
            let lines = std::iter::once("first".to_owned()).chain((1..4097).map(|n| format!("line {n}")));
            read(logs, cx, lines.map(|m| line("agent", 1, boot, &m)).collect(), Vec::new());
            logs.message(Msg::Command("select-all".into()), cx);
            read(logs, cx, vec![line("agent", 1, boot, "tail")], Vec::new());
            logs.slice = Duration::ZERO;
            logs.set_search("since:all program:all -first -omit".into(), cx);
            logs.query_changed(cx);
            let n = logs.filters;
            for slices in 1..=64 {
                let walked = logs.filter.as_ref().is_some_and(|f| f.next == logs.lines.len());
                logs.message(Msg::FilterOn(n), cx);
                if logs.filter.is_none() {
                    return Some((slices, logs.list.state().selected.iter().copied().eq(0..4096), logs.selected));
                }
                if walked {
                    let last = logs.lines.len() - 1;
                    read(logs, cx, vec![line("agent", 1, boot, "tail")], vec![(last, "omit".into())]);
                }
            }
            None
        });
        if !matches!(got, Some(Some((_, true, Some(1))))) {
            wrong.push(format!("a log written to while a filter carries the selection over: slices, rows 0 to 4095, and line {got:?}"));
        }
        window.close();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Only the test's child changes directory or opens Logs. Keep its
    /// settings, runtime sockets and source log in the same private folder.
    fn run_alone(log: (&str, &str), env: &[(&str, &str)]) -> Option<std::path::PathBuf> {
        const MARK: &str = "olo-logs-test";
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let mut folder = None;
        if olo_kit::lint::own_program_with(test, |child| {
            let root = folder.insert(crate::test_dir::new("logs-")).path();
            let path = root.join(log.0);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, log.1).unwrap();
            std::fs::create_dir(root.join("config")).unwrap();
            std::fs::write(root.join(MARK), test).unwrap();
            child
                .env_clear()
                .current_dir(root)
                .env("HOME", root)
                .env("TMPDIR", root)
                .env("XDG_RUNTIME_DIR", root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("OLO_LANGUAGE", "en")
                .envs(["OLO_DATA", "CARGO_MANIFEST_DIR"].into_iter().filter_map(|key| Some((key, std::env::var_os(key)?))))
                .envs(env.iter().copied());
        })
        .is_some()
        {
            return None;
        }
        let root = std::env::current_dir().unwrap();
        assert_eq!(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), Some(root.as_os_str()));
        assert_eq!(std::env::var_os("XDG_CONFIG_HOME").as_deref(), Some(root.join("config").as_os_str()));
        assert_eq!(std::fs::read_to_string(root.join(MARK)).unwrap(), test);
        assert_eq!(std::fs::read_to_string(root.join(log.0)).unwrap(), log.1);
        Some(root)
    }

    /// More text for a line in the window (a backtrace's frame, a log's last
    /// line ended later) judges its row by the search again: it comes in
    /// (`tail`) or goes (`-tail`), counted in the warnings, and the
    /// selection stays on the line it was on, which Copy copies; a selected
    /// line that goes is no longer selected, the pane under the list
    /// emptied, and where one row of those selected is left, it is the
    /// line shown there and copied. A line that grows twice is judged by
    /// what came the second time too, the words found the first time
    /// kept, and what is kept of them is one line's for each process, up
    /// to 4097: a line and its frame a thousand times from one process,
    /// then from 5000 others, then the word for the last. The row stayed
    /// as it was; after Select All, the one left wasn't shown; what was
    /// kept grew with every line that grew. Run alone, in a process of
    /// its own, with a folder of its own for the settings Logs keeps.
    #[test]
    fn a_continuation_moves_its_row_into_or_out_of_a_search() {
        use super::{Level, Line, Msg, Update, View as _};
        let Some(dir) = run_alone(("agent.log", ""), &[]) else { return };
        let _lint = olo_kit::lint::Lint::new();
        let log = dir.join("agent.log");
        let line = |message: &&str| Line { time: 1, program: "agent".into(), pid: 0, level: Level::Warning, message: (*message).into(), olo: true, boot: [0; 16] };
        // The search, its lines, the row selected (None: Select All) and
        // what comes for lines, each a read of its own; then the rows, the
        // warnings, the line selected (none: "") and the rows selected,
        // the anchor and the cursor.
        type Case<'a> = (&'a str, [&'a str; 3], Option<usize>, &'a [(usize, &'a str)], (usize, usize, &'a str, &'a [usize], Option<usize>, Option<usize>));
        let cases: [Case; 6] = [
            ("tail", ["first tail", "one", "last tail"], Some(1), &[(1, "#1 tail")], (3, 3, "last tail", &[2], Some(2), Some(2))),
            ("-tail", ["first", "one", "last"], Some(2), &[(1, "#1 tail")], (2, 2, "last", &[1], Some(1), Some(1))),
            ("-tail", ["first", "one", "last"], Some(1), &[(1, "#1 tail")], (2, 2, "", &[], None, None)),
            ("-tail", ["first", "one", "last"], None, &[(0, "#0 tail"), (1, "#1 tail")], (1, 1, "last", &[0], None, None)),
            ("tail", ["first tail", "one", "last tail"], Some(1), &[(1, "#1 more"), (1, "#1 tail")], (3, 3, "last tail", &[2], Some(2), Some(2))),
            ("-tail", ["first", "one", "last"], Some(2), &[(1, "#1 tail"), (1, "#1 more")], (2, 2, "last", &[1], Some(1), Some(1))),
        ];
        let mut wrong = Vec::new();
        for (search, messages, row, grown, (rows, warnings, chosen, at, at_anchor, at_cursor)) in cases {
            let (settings, log) = (super::Settings { search: format!("since:all {search}"), ..super::Settings::default() }, log.clone());
            let window = olo_kit::open_window(super::WindowOptions::new("Logs", 1100.0, 520.0), move |cx| super::Logs::new(settings, Some(log), cx));
            let (tx, rx) = std::sync::mpsc::channel();
            let lines: Vec<Line> = messages.iter().map(line).collect();
            let more: Vec<(usize, String)> = grown.iter().map(|&(i, t)| (i, t.to_owned())).collect();
            window.update(move |logs, cx| {
                let generation = logs.generation.load(std::sync::atomic::Ordering::SeqCst);
                logs.message(Msg::Read(generation, Update::Lines { new: lines, more: Vec::new() }), cx);
                match row {
                    Some(row) => {
                        logs.list.state_mut().select(row);
                        logs.message(Msg::Selected, cx);
                    }
                    None => logs.message(Msg::Command("select-all".into()), cx),
                }
                for m in more {
                    logs.message(Msg::Read(generation, Update::Lines { new: Vec::new(), more: vec![m] }), cx);
                }
                let state = logs.list.state();
                let rows_selected = (state.selected.iter().copied().collect::<Vec<_>>(), state.anchor, state.cursor);
                let _ = tx.send((logs.view.len(), logs.warnings, logs.selected_text(), logs.detail.read(cx).text().to_owned(), rows_selected));
            });
            let got = rx.recv_timeout(std::time::Duration::from_secs(75));
            window.close();
            let Ok((shown, counted, copied, detail, (selected, anchor, cursor))) = got else {
                wrong.push(format!("{search}, row {row:?}, {grown:?}: no answer"));
                continue;
            };
            let says = |text: &str, after: &str| if chosen.is_empty() { text.is_empty() } else { text.ends_with(&format!("{after}{chosen}")) };
            let right = shown == rows && counted == warnings && says(&copied, ": ") && says(&detail, "\n\n") && selected == at && (anchor, cursor) == (at_anchor, at_cursor);
            if !right {
                let selection = format!("rows selected {selected:?}, anchor {anchor:?}, cursor {cursor:?}");
                wrong.push(format!("{search}, row {row:?}, {grown:?}: rows {shown}, warnings {counted}, copied {copied:?}, detail {detail:?}, {selection}"));
            }
        }
        let settings = super::Settings { search: "since:all needle".into(), ..super::Settings::default() };
        let window = olo_kit::open_window(super::WindowOptions::new("Logs", 1100.0, 520.0), move |cx| super::Logs::new(settings, Some(log), cx));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |logs, cx| {
            let generation = logs.generation.load(std::sync::atomic::Ordering::SeqCst);
            let mut kept = Vec::new();
            for (k, pid) in std::iter::repeat_n(0, 1000).chain(1..=5000).enumerate() {
                let line = Line { time: 1, program: "agent".into(), pid, level: Level::Warning, message: "head".into(), olo: true, boot: [0; 16] };
                logs.message(Msg::Read(generation, Update::Lines { new: vec![line], more: Vec::new() }), cx);
                logs.message(Msg::Read(generation, Update::Lines { new: Vec::new(), more: vec![(k, "  frame".into())] }), cx);
                if k == 999 {
                    kept.push(logs.words_met.len());
                }
            }
            kept.push(logs.words_met.len());
            let rows = logs.view.len();
            logs.message(Msg::Read(generation, Update::Lines { new: Vec::new(), more: vec![(5999, "  a needle".into())] }), cx);
            let _ = tx.send((kept, rows, logs.view.clone()));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(75));
        window.close();
        match got {
            Ok((kept, 0, view)) if kept.len() == 2 && kept[0] == 1 && kept[1] <= 4097 && view == [5999] => {}
            got => wrong.push(format!("6000 lines and frames: kept for each, rows before the word, rows after: {got:?}")),
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The bar's filters read in the person's language: Program's name and what it says
    /// with nothing chosen, and what the level and the time say (Fault: every filter in the
    /// bar was English in every language, the bar's Live and the list around it German.)
    /// Run alone, in a process of its own, in German, on a log of its own, with a folder of
    /// its own for the settings Logs keeps.
    #[test]
    fn the_bar_reads_in_german() {
        use olo_kit::lint;
        let log = ("olo-pool.log", "2026-12-09T10:00:00Z  INFO olo: ready\n2026-12-09T10:00:01Z  WARN olo: an account paused\n");
        let Some(dir) = run_alone(log, &[("OLO_LANGUAGE", "de")]) else { return };
        let _lint = olo_kit::lint::Lint::new();
        assert_eq!(olo_kit::words::tr("Program"), "Programm", "not in German: no German catalog in Olo's data?");
        let log = dir.join("olo-pool.log");
        let settings = super::Settings { search: "olo".into(), ..Default::default() };
        let window = olo_kit::open_window(super::WindowOptions::new("Logs", 1100.0, 520.0), move |cx| super::Logs::new(settings, Some(log), cx));
        lint::until_drawn(&window, "the two lines", |logs, _| logs.loaded && logs.filter.is_none());
        let nodes = lint::nodes(&window);
        for (name, says) in [("Programm", "Programm: Olo-Programme"), ("Stufe", "Stufe: Info und höher"), ("Zeit", "Zeit: Seit dem Start")] {
            assert!(nodes.iter().any(|n| n.role == "ComboBox" && n.name.as_deref() == Some(name) && n.value.as_deref() == Some(says)), "missing “{says}”");
        }
        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Suche leeren")), "missing the search field’s clear button");
        let clear = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Leeren")).unwrap();
        let needed = lint::drawn(&window, |_| {
            f32::from(super::style::text_width("Leeren", super::style::PLAIN_SIZE, super::style::ui_font(super::FontWeight::NORMAL))) + 2.0 * super::m::TEXT_INSET
        });
        assert!(clear.width >= needed, "the filter bar has {} points for Leeren, which needs {needed}", clear.width);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("2 Zeilen, 1 Warnung")));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |logs, cx| {
            logs.list.state_mut().select(1);
            logs.selection_changed(cx);
            let _ = tx.send((logs.title(), logs.detail.read(cx).text().to_owned()));
        });
        let (title, detail) = rx.recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert!(title.contains("olo-pool.log") && title.ends_with("Protokollanzeige"), "{title}");
        assert!(detail.contains("Warnung") && detail.ends_with("an account paused"), "{detail}");
    }
}

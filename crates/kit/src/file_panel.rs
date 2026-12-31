//! BFilePanel: the Open, Save and folder panels every app shares.
//! [`show`] opens one in a window of its own (on a looper of its own)
//! and calls back once with the answer, there, then closes it: the
//! caller sends itself a message from that (BFilePanel's way). Folders are listed on a worker
//! thread, so a slow disk never stalls the window, and listed again the
//! moment they change on disk (`watch`), the selection kept. A panel can
//! offer filters (a Show pop-up: by glob or by MIME type), choose several
//! files at once, and carry an app's extra choices (a check box or a
//! pop-up each, above the buttons).
//!
//! As Tracker's windows, its list has Name, Kind, Size and Modified,
//! sorted by a column's header (folders first); its folder pop-up also
//! goes to the standard folders, favourites and recent folders
//! (`places`, shared with Tracker's Go menu), and adds or takes away the
//! folder shown as a favourite. Space takes a look at the selected file
//! in the Viewer (`olo-viewer --look`, over the panel by the handle it
//! exported, `--over=`: Space again, or Escape there, puts it away). The
//! look follows the panel's list, as Quick Look does: its arrows ask the
//! panel for the file before or after (`step -1`/`step 1` on its stdout),
//! and the panel, its selection moved there, tells it what to show (the
//! path on its stdin), as it does when its selection moves by itself.
//!
//! Go to File or Folder is here as in Tracker, by the same keys (⇧⌘G
//! unless changed; and `/` or `~` typed in the list starts a path with
//! it): [`crate::go_to`]'s window, a path typed with completion. A
//! folder's is where the panel goes; a file's, its folder with the file
//! selected (Save: its name in the name's field).

use std::{
    collections::{BTreeSet, HashSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::SystemTime,
};

use olo_interface::{
    Bounds, Child, ClickEvent, Corner, Cx, Element, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, PathBuilder, Pixels, Point, SharedString, Styled as _, View, WindowHandle,
    canvas, div, point, px,
};
use olo_kit_base::{
    files::{self, Kind},
    metrics as m, places,
};

use crate::{
    WindowOptions, icons,
    menu::{self, Menu},
    open_with, style, theme,
    widgets::{Button, CheckBox, Column, ColumnListView, ListModel, MenuField, SCROLL_BAR, StringView, TextControl, TextField, TextFieldEvent, text_field},
};

/// A good window size for a panel.
pub const PANEL_SIZE: (f32, f32) = (560.0, 420.0);

/// A grouped byte count can be wider than a scaled size. Try all
/// three Russian byte forms and the last whole MB before a GB.
pub fn size_width() -> f32 {
    thread_local! {
        static SAVED: std::cell::Cell<Option<(&'static str, f32)>> = const { std::cell::Cell::new(None) };
    }
    let language = crate::words::current().code;
    if let Some((code, width)) = SAVED.get()
        && code == language
    {
        return width;
    }
    let width =
        [1020, 1021, 1022, 1023, 1023 << 20].into_iter().map(|n| f32::from(style::text_width(files::format_size(n), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)))).fold(0.0, f32::max).ceil()
            + 2.0 * m::CELL_INSET;
    SAVED.set(Some((language, width)));
    width
}

/// Measure every kind once per language so opening a different folder
/// leaves the columns in place. A longer name still has its tip.
fn kind_width() -> f32 {
    thread_local! {
        static SAVED: std::cell::Cell<Option<(&'static str, f32)>> = const { std::cell::Cell::new(None) };
    }
    let language = crate::words::current().code;
    if let Some((code, width)) = SAVED.get()
        && code == language
    {
        return width;
    }
    let labels = Kind::ALL.into_iter().map(Kind::display_name).chain(KindLabel::ALL.map(KindLabel::name));
    let widest = labels.map(|label| f32::from(style::text_width(label, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)))).fold(0.0, f32::max);
    let width = (widest.ceil() + 2.0 * m::CELL_INSET).clamp(96.0, 132.0);
    SAVED.set(Some((language, width)));
    width
}

/// Width in points for a Modified column, including the cell insets.
/// Measure once per language on this looper. Keep the column still
/// when the clock switches between 12 and 24 hours.
pub fn modified_width() -> f32 {
    thread_local! {
        static SAVED: std::cell::Cell<Option<(&'static str, f32)>> = const { std::cell::Cell::new(None) };
    }
    let language = crate::words::current().code;
    if let Some((code, width)) = SAVED.get()
        && code == language
    {
        return width;
    }
    let mut width = 0.0_f32;
    for month in 1..=12 {
        let date = crate::clock::written_date(2026, month, 28, true, true);
        for hour in [10, 22] {
            let text = crate::clock::with_time(&date, &crate::clock::time(hour, 58, None, false));
            width = width.max(f32::from(style::text_width(text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))));
        }
    }
    let width = width.ceil() + 2.0 * m::CELL_INSET;
    SAVED.set(Some((language, width)));
    width
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Open,
    Save,
    /// Choose a folder: the selected one, or the one shown.
    Folder,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PanelResult {
    Chosen(PathBuf),
    /// What an Open panel made [`multiple`](FilePanel::multiple) chose:
    /// one file or more.
    Several(Vec<PathBuf>),
    Cancelled,
}

/// A filter a panel offers in its Show pop-up: the files whose names match
/// one of `globs` (`*.pdf`, ignoring case) or whose type is one of `types`
/// (`image/*`, `text/plain`; a kind of one counts). Folders always show.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Filter {
    pub name: String,
    pub globs: Vec<String>,
    pub types: Vec<String>,
}

impl Filter {
    pub fn new(name: impl Into<String>) -> Self {
        Filter { name: name.into(), ..Default::default() }
    }

    pub fn glob(mut self, glob: impl Into<String>) -> Self {
        self.globs.push(glob.into());
        self
    }

    pub fn mime(mut self, mime: impl Into<String>) -> Self {
        self.types.push(mime.into());
        self
    }

    /// Whether a file called `name`, of type `mime`, shows.
    pub fn matches(&self, name: &str, mime: &str) -> bool {
        let lower = name.to_lowercase();
        self.globs.iter().any(|g| olo_xdg::mime::glob(&g.to_lowercase(), &lower)) || self.types.iter().any(|t| olo_xdg::mime::is_a(mime, t))
    }
}

/// An app's extra choice beside the list ("Open read-only", "Encoding"): a
/// check box, `value` "true" or "false", if it has no `options`; else a
/// pop-up of them, (id, label) each, `value` the chosen one's id.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub options: Vec<(String, String)>,
    pub value: String,
}

/// A Save panel's format: an option of its Format pop-up ([`FilePanel::format`])
/// with the file name extensions that say it (lowercase, without the dot),
/// the first the one a name is given. `added`: Save gives a name without
/// one of them the first (a format whose files are told by their names);
/// else a name is saved as typed.
#[derive(Debug, Clone, PartialEq)]
pub struct Extensions {
    pub option: String,
    pub extensions: Vec<String>,
    pub added: bool,
}

/// The note under a Save panel's Format pop-up, for one of its formats
/// ([`FilePanel::notes`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    /// Being worked out, in secondary ink: Save waits for it.
    Checking(SharedString),
    /// Nothing is lost, in secondary ink.
    Keeps(SharedString),
    /// Something is: the warning look ([`inline_warning`](crate::widgets::inline_warning)).
    Loses(SharedString),
}

/// The line at the top of a Save panel's fields: why it opened, in the
/// panel's ink, or why the save it answered was refused, in the inline
/// error's look ([`FilePanel::reason`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Reason {
    Says(SharedString),
    Refused(SharedString),
}

/// A question that stands in for a Save panel's fields when its app's
/// check asks one ([`Verdict::Ask`]): an alert card (a warning's, or a
/// note's), with Cancel and `action`, the default. Its `tag` is the app's,
/// given back in the answer when `action` answers it.
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub title: SharedString,
    /// Its paragraphs, an empty line apart.
    pub detail: SharedString,
    pub warning: bool,
    pub action: SharedString,
    pub tag: String,
}

/// What an app's check makes of the path a Save panel is about to answer
/// with ([`FilePanel::check`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// As any name: asked about if a file is there, else the answer.
    Go,
    /// This question in place of the panel's own about replacing the file
    /// at the name. It is shown only when a file is there: for anything
    /// else at the name the panel goes on as for [`Verdict::Go`]. (No
    /// verdict asks about a new name.)
    Ask(Card),
    /// Not saved there: the panel stays, this reason in the error look.
    Refuse(SharedString),
    /// As [`Verdict::Refuse`], and this name put in the field in place of
    /// the one typed, its stem selected to type over, as the panel opens.
    RefuseAs(SharedString, OsString),
}

/// How a Save panel opened again asks about its name: the question about
/// replacing the file there, or the app's check run first, as Save
/// runs it. Either waits for the notes of its folder, and answers
/// nothing when the name is free.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Again {
    Question,
    Check,
}

type Check = Arc<dyn Fn(&Path, &[Choice]) -> Verdict + Send + Sync>;
type OnChange = Arc<dyn Fn(&Path, &[Choice]) + Send + Sync>;

/// A panel to show: what it's for and what it offers.
#[derive(Clone)]
pub struct FilePanel {
    mode: Mode,
    dir: PathBuf,
    name: OsString,
    /// Lowercase extensions to offer ("pdf"); empty means everything.
    types: Vec<String>,
    filters: Arc<Vec<Filter>>,
    filter: usize,
    multiple: bool,
    initial_files: BTreeSet<OsString>,
    message: Option<SharedString>,
    pick_folders: bool,
    action_label: Option<SharedString>,
    choices: Vec<Choice>,
    /// Which of `choices` is the format, and its options' extensions.
    format: Option<(usize, Arc<Vec<Extensions>>)>,
    /// Each format's note, by its option's id, and the folder they were
    /// worked out for (a note can depend on the folder: the panel waits
    /// for the notes of the folder it shows).
    notes: Vec<(String, Note)>,
    notes_dir: Option<PathBuf>,
    reason: Option<Reason>,
    check: Option<Check>,
    on_change: Option<OnChange>,
    /// Opened again for the same save: how it asks about its name.
    again: Option<Again>,
    /// Its window's size, for one opened again.
    size: Option<(f32, f32)>,
    /// The app it's shown for (its id): whose panels' sorting it opens
    /// with and keeps. This app's own, unless told ([`FilePanel::app`]).
    app: String,
}

/// The file panel's columns, by their titles (what an app's sorting is
/// kept by: `places::sorted`).
const COLUMNS: [&str; 4] = ["Name", "Kind", "Size", "Modified"];

impl FilePanel {
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        Self::new(Mode::Open, dir.into(), OsString::new())
    }

    /// A Save panel in `dir`, proposing `name`.
    /// Save keeps the exact basename of a proposed or selected file until
    /// the field is edited. The format can add an extension as described
    /// in [`Extensions`].
    pub fn save(dir: impl Into<PathBuf>, name: impl Into<OsString>) -> Self {
        Self::new(Mode::Save, dir.into(), name.into())
    }

    /// A panel that picks a folder, starting in `dir`.
    pub fn folder(dir: impl Into<PathBuf>) -> Self {
        Self::new(Mode::Folder, dir.into(), OsString::new())
    }

    fn new(mode: Mode, dir: PathBuf, name: OsString) -> Self {
        FilePanel {
            mode,
            dir,
            name,
            types: Vec::new(),
            filters: Arc::default(),
            filter: 0,
            multiple: false,
            initial_files: BTreeSet::new(),
            message: None,
            pick_folders: false,
            action_label: None,
            choices: Vec::new(),
            format: None,
            notes: Vec::new(),
            notes_dir: None,
            reason: None,
            check: None,
            on_change: None,
            again: None,
            size: None,
            app: crate::app_id().to_owned(),
        }
    }

    /// Shown for another app (the portal's, for the program that asked):
    /// its panels are sorted as that app's were last, and how this one
    /// is left is kept for its next (`places::sorted_for`).
    pub fn app(mut self, id: impl Into<String>) -> Self {
        self.app = id.into();
        self
    }

    /// Only offer files with these extensions (folders always show).
    pub fn types(mut self, exts: &[&str]) -> Self {
        self.types = exts.iter().map(|e| e.to_lowercase()).collect();
        self
    }

    /// Offer `filters` in a Show pop-up (the first 64), starting with
    /// `current`.
    pub fn filters(mut self, filters: Vec<Filter>, current: usize) -> Self {
        let filters: Vec<Filter> = filters.into_iter().take(64).collect();
        self.filter = current.min(filters.len().saturating_sub(1));
        self.filters = Arc::new(filters);
        self
    }

    /// Let an Open panel choose several files (⇧ and ⌘ clicks): the answer
    /// is then [`PanelResult::Several`].
    pub fn multiple(mut self) -> Self {
        self.multiple = self.mode == Mode::Open;
        self
    }

    /// Show a short message above the buttons. It wraps to the panel width
    /// so a detail such as the recipient stays visible in a narrow window.
    pub fn message(mut self, text: impl Into<SharedString>) -> Self {
        self.message = Some(text.into());
        self
    }

    /// Select the listed files in the initial folder when it opens. The
    /// user can change the selection before pressing Open. A single-file
    /// panel selects only the first match in the panel's sort order.
    pub fn preselect(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        if self.mode == Mode::Open {
            self.initial_files = paths.into_iter().filter(|path| path.parent() == Some(self.dir.as_path())).filter_map(|path| path.file_name().map(OsStr::to_owned)).collect();
        }
        self
    }

    /// An Open panel can confirm folders as well as files. Double-click
    /// still enters a folder. The confirmation button uses `action`.
    pub fn with_folders(mut self, action: impl Into<SharedString>) -> Self {
        if self.mode == Mode::Open {
            self.pick_folders = true;
            self.action_label = Some(action.into());
        }
        self
    }

    /// Offer the app's own `choices` above the buttons.
    pub fn choices(mut self, choices: Vec<Choice>) -> Self {
        self.choices = choices;
        self
    }

    /// A Save panel's Format pop-up, `choice` (a pop-up: its options the
    /// formats, by id), under the name and before the other choices. The
    /// name and the format agree: choosing a format gives the name the
    /// format's first extension in place of the one it has (or after it,
    /// when it has none of the formats'), and a name typed with one of a
    /// format's extensions (matched without regard to case) chooses that
    /// format. On Save a format whose extensions are `added` gives the name
    /// its first when it has none of them. Its note ([`Self::notes`]) is
    /// shown under it, and a note being worked out holds Save.
    pub fn format(mut self, choice: Choice, extensions: Vec<Extensions>) -> Self {
        if self.mode == Mode::Save {
            self.choices.insert(0, choice);
            self.format = Some((0, Arc::new(extensions)));
        }
        self
    }

    /// The Format pop-up's notes, by its options' ids, for the folder the
    /// panel was asked to open in (an app changes them as they change,
    /// with [`PanelMsg::Notes`]). Save waits while the notes it has are
    /// another folder's: one the panel opened in place of a folder that
    /// isn't there, or one it went to since.
    pub fn notes(mut self, notes: Vec<(String, Note)>) -> Self {
        self.notes = notes;
        self.notes_dir = Some(self.dir.clone());
        self
    }

    /// The line at the top of a Save panel's fields.
    pub fn reason(mut self, reason: Reason) -> Self {
        self.reason = Some(reason);
        self
    }

    /// Before a Save panel answers with a path (its name given the format's
    /// extension), `check` says what of it, on a worker: as any name, a
    /// question first, or refused ([`Verdict`]). One check runs at a time
    /// for a panel; Save pressed again on the same name, folder and
    /// choices waits for the one under way.
    pub fn check(mut self, check: impl Fn(&Path, &[Choice]) -> Verdict + Send + Sync + 'static) -> Self {
        self.check = Some(Arc::new(check));
        self
    }

    /// `on_change` hears, on the panel's looper, the folder a Save panel
    /// went to and its choices as they are, each time either changes: an
    /// app whose notes depend on them sends new ones.
    pub fn on_change(mut self, on_change: impl Fn(&Path, &[Choice]) + Send + Sync + 'static) -> Self {
        self.on_change = Some(Arc::new(on_change));
        self
    }

    /// Opens asking whether to replace the file at the name it proposes
    /// (one that came there since the panel before answered). An answer
    /// to that question says so ([`Answer::again`]).
    pub fn asking_replace(mut self) -> Self {
        self.again = (self.mode == Mode::Save).then_some(Again::Question);
        self
    }

    /// Opens running the app's check on the name it proposes, as Save
    /// does: its question when it has one, or the panel's own when a file
    /// is there (a save asked again once what it would have done there
    /// changed). With nothing there, it waits for Save to be pressed.
    pub fn checking_again(mut self) -> Self {
        self.again = (self.mode == Mode::Save).then_some(Again::Check);
        self
    }

    /// Opens at this size (that of a panel before it, for the same save).
    pub fn size(mut self, width: f32, height: f32) -> Self {
        self.size = Some((width, height));
        self
    }
}

/// Where a name's extension starts (its dot), when it has one: not a
/// name's first character, which makes a hidden file of one with none.
fn extension_at(name: &str) -> Option<usize> {
    name.rfind('.').filter(|&at| at > 0)
}

/// The extension of `name`, lowercase, when it has one.
fn extension_of(name: &OsStr) -> Option<String> {
    Some(Path::new(name).extension()?.to_str()?.to_lowercase())
}

/// What a panel came to: the result, the filter chosen (if any were
/// offered), the choices as made, and the folder it ended in.
#[derive(Debug, Clone)]
pub struct Answer {
    pub result: PanelResult,
    pub filter: Option<usize>,
    pub choices: Vec<Choice>,
    pub dir: PathBuf,
    /// A Save panel that asked whether to replace the file at the name it
    /// chose: which file that was, by the time it asked (its links
    /// followed), for a save to check it is the one it replaces. None when
    /// the file wasn't a plain one, or wasn't there.
    pub replacing: Option<files::Identity>,
    /// The tag of the app's question ([`Card`]) its action answered.
    pub card: Option<String>,
    /// The question answered was the one the panel opened again with
    /// ([`FilePanel::asking_replace`], [`FilePanel::checking_again`]),
    /// still up as it was asked: no Cancel, other name, folder or row
    /// ended it.
    pub again: bool,
    /// The note shown under the Format pop-up for the format chosen, as
    /// it was when the panel answered: an app checks the save against
    /// what the person was told.
    pub note: Option<Note>,
    /// The size its window was, for another opened for the same save.
    pub size: (f32, f32),
}

type OnDone = Box<dyn FnOnce(Answer) + Send>;

/// Opens `panel` in a window titled `title`; `on_done` gets the answer
/// once (Cancelled if the window is closed), on the panel's looper, and
/// the window closes.
pub fn show(title: impl Into<SharedString>, panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> WindowHandle<PanelView> {
    show_in(panel_options(title, &panel), panel, on_done)
}

/// Open a panel on its own looper over the requesting window, even
/// if the user has switched windows. Closing the parent cancels the panel.
pub fn show_over(parent: crate::WindowId, title: impl Into<SharedString>, panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> WindowHandle<PanelView> {
    let options = panel_options(title, &panel).closes_with_parent();
    crate::open_window_over(parent, options, build_panel(panel, on_done))
}

fn panel_options(title: impl Into<SharedString>, panel: &FilePanel) -> WindowOptions {
    let mut options = window_options(title);
    if let Some(size) = panel.size {
        options.size = size;
    }
    options
}

/// A panel's window, titled `title`, for [`show_in`] (to open it over
/// another program's window: `.foreign_parent(handle)`).
pub fn window_options(title: impl Into<SharedString>) -> WindowOptions {
    WindowOptions::new(title, PANEL_SIZE.0, PANEL_SIZE.1).min_size(440.0, 300.0).dialog()
}

/// [`show`] in a window opened with `options`; it takes the keyboard.
/// A window that can't be opened answers Cancelled, as one closed before
/// an answer does.
pub fn show_in(options: WindowOptions, panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> WindowHandle<PanelView> {
    crate::open_window(options, build_panel(panel, on_done))
}

fn build_panel(panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> impl FnOnce(&mut Cx<PanelView>) -> PanelView + Send + 'static {
    let mut unanswered = Unanswered { on_done: Some(Box::new(on_done)), cancelled: Some(cancelled(&panel)) };
    move |cx| {
        cx.activate_window();
        let on_done = unanswered.on_done.take().expect("a panel's view is built once");
        PanelView::new(panel, on_done, cx)
    }
}

/// A panel's answer while its window is being opened: Cancelled, if it
/// is dropped before the panel's view takes it.
struct Unanswered {
    on_done: Option<OnDone>,
    cancelled: Option<Answer>,
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if let (Some(on_done), Some(cancelled)) = (self.on_done.take(), self.cancelled.take()) {
            on_done(cancelled);
        }
    }
}

/// `panel` cancelled as it was asked, before its window opened.
pub fn cancelled(panel: &FilePanel) -> Answer {
    Answer {
        result: PanelResult::Cancelled,
        filter: (!panel.filters.is_empty()).then_some(panel.filter),
        choices: panel.choices.clone(),
        dir: panel.dir.clone(),
        replacing: None,
        card: None,
        again: false,
        note: None,
        size: panel.size.unwrap_or(PANEL_SIZE),
    }
}

/// Open a file panel over the window that asked for it.
pub fn show_here(cx: &mut olo_interface::WindowCx, title: impl Into<SharedString>, panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> Option<olo_interface::LocalWindow<PanelView>> {
    crate::open_window_here(cx, window_options(title), move |cx| {
        cx.activate_window();
        PanelView::new(panel, Box::new(on_done), cx)
    })
}

/// Extra descriptions for the Kind column. The panel still opens the
/// file by its own name and never offers a launcher's command.
#[derive(Debug, Clone, Copy, Hash)]
enum KindLabel {
    Launcher,
    BrokenLauncher,
    Downloading,
}

impl KindLabel {
    const ALL: [Self; 3] = [Self::Launcher, Self::BrokenLauncher, Self::Downloading];

    /// Whether OTalk can change this label. A copied launcher may have
    /// any name, and the parser omits it while OTalk is off.
    fn read(path: &Path) -> (Option<Self>, bool) {
        let name = path.file_name().unwrap_or_default().as_encoded_bytes();
        if name.ends_with(files::DOWNLOADING.as_bytes()) {
            return (Some(Self::Downloading), false);
        }
        if !name.ends_with(b".desktop") {
            return (None, false);
        }
        let apps = olo_xdg::experimental::generation();
        let Some(entry) = olo_xdg::launcher::read(path) else {
            let hidden = !olo_xdg::experimental::otalk_enabled() || apps != olo_xdg::experimental::generation();
            return (None, hidden);
        };
        let label = if olo_xdg::launcher::missing_program(&entry).is_some() { Self::BrokenLauncher } else { Self::Launcher };
        (Some(label), entry.is_otalk())
    }

    fn name(self) -> &'static str {
        match self {
            Self::Launcher => crate::tr!("Launcher"),
            Self::BrokenLauncher => crate::tr!("Broken Launcher"),
            Self::Downloading => crate::words::tr_keyed("File Downloading", "Downloading"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    raw_name: OsString,
    name: String,
    difference: olo_kit_base::names::Difference,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
    kind: Kind,
    label: Option<KindLabel>,
    otalk: bool,
    /// Which filters it matches, a bit each (worked out with the listing,
    /// off the looper, so choosing another filter is instant).
    fits: u64,
}

/// What a panel is told.
#[derive(Clone)]
pub enum PanelMsg {
    /// The folder shown changed on disk.
    Changed,
    /// A listing for this visit to a folder.
    Listed(u64, PathBuf, Result<Vec<Item>, String>),
    /// The look's arrow: this many files on.
    LookStep(isize),
    /// The handle the window is exported as.
    Exported(Option<String>),
    /// A header clicked.
    Sorted,
    Selected,
    /// A row opened.
    Open(usize),
    /// A row's menu asked for, there.
    Context(Point<Pixels>),
    /// What was chosen from it.
    Menu(String),
    /// The folder pop-up, under its button.
    PathMenu(Bounds<Pixels>),
    Home,
    /// An app's choice set (which, its value).
    Choice(usize, String),
    Filter(usize),
    /// Return in Save's name.
    Save,
    /// Save's name changed.
    Named,
    /// The Format pop-up's notes, by its options' ids, from the app, and
    /// the folder they were worked out for.
    Notes(Vec<(String, Note)>, PathBuf),
    /// Why the panel opened, said anew by the app as what it saves
    /// changes ([`FilePanel::reason`]).
    Reason(Reason),
    /// What the check of a name found, on a worker: the check it
    /// answers (an answer for a name, folder, choice or document that has
    /// changed since is dropped), and the path.
    Checked(u64, PathBuf, Checked),
    /// Replace the file that's there, or don't.
    Replace(bool),
    Cancel,
    Ok,
    /// Go to File or Folder went to this path.
    GoTo(PathBuf),
    /// New Folder (Save and Folder): one made in the folder shown, named in place.
    NewFolder,
    /// The folder made on a worker in the folder shown on this visit to it, or why not.
    FolderMade(u64, Result<MadeFolder, String>),
    /// A new folder's name typed and taken (Return).
    NameDone,
    /// The new folder given the name typed for it on a worker, or why not.
    FolderNamed(Named),
    /// Whether this folder takes new folders, as it was listed.
    Writable(PathBuf, bool),
}

/// `from` renamed `to`, never over what has that name (`RENAME_NOREPLACE`).
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let (from, to) = (std::ffi::CString::new(from.as_os_str().as_bytes())?, std::ffi::CString::new(to.as_os_str().as_bytes())?);
    // SAFETY: two paths alive for the call.
    if unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A folder New Folder made: its name, and which folder it is (device and inode), whatever
/// has that name by the time it is given another.
#[derive(Clone, Debug)]
pub struct MadeFolder {
    raw: OsString,
    id: (u64, u64),
}

impl MadeFolder {
    /// The folder `raw` in `dir`, as it is now.
    fn at(dir: &Path, raw: OsString) -> std::io::Result<MadeFolder> {
        use std::os::unix::fs::MetadataExt as _;
        let there = std::fs::symlink_metadata(dir.join(&raw))?;
        if !there.is_dir() {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok(MadeFolder { raw, id: (there.dev(), there.ino()) })
    }

    /// Whether it is what has the name `name` in `dir`: none where nothing has. (Looked at once:
    /// between two looks another could come, or it could go.)
    fn look(&self, dir: &Path, name: &OsStr) -> Option<bool> {
        use std::os::unix::fs::MetadataExt as _;
        #[cfg(test)]
        tests::meanwhile(dir, "looked for");
        let there = dir.join(name).symlink_metadata().ok()?;
        #[cfg(test)]
        tests::meanwhile(dir, "seen");
        Some(there.is_dir() && (there.dev(), there.ino()) == self.id)
    }

    /// Given the name `to` in `dir`, never over what has it, and only while it is the
    /// folder that was made.
    fn rename(&self, dir: &Path, to: &OsStr) -> std::io::Result<()> {
        let is_at = |name| if self.look(dir, name) == Some(true) { Ok(()) } else { Err(std::io::ErrorKind::NotFound.into()) };
        is_at(&self.raw)?;
        let (from, target) = (dir.join(&self.raw), dir.join(to));
        rename_new(&from, &target).map_err(|e| olo_files::file::rename_error(&from, &target, e))?;
        #[cfg(test)]
        tests::meanwhile(dir, "renamed");
        // (Whatever else has the name now keeps it: whose that is can't be told.)
        is_at(to)
    }
}

/// A new folder being given its name: the visit on which it was typed, and where the folder is
/// till then.
struct Renaming {
    visit: u64,
    from: PathBuf,
}

/// How a new folder came by the name typed for it.
#[derive(Clone)]
pub struct Named {
    dir: PathBuf,
    /// The visit to it on which the name was taken.
    visit: u64,
    folder: MadeFolder,
    typed: String,
    /// Whether it is then chosen ([`PanelView::name_done`]).
    choose: bool,
    /// Why not, and whether another name can be typed (the folder is still there).
    refused: Option<(String, bool)>,
    /// Another has the name it was made with since.
    taken: bool,
}

/// A folder New Folder made, its name being edited in its row.
struct Naming {
    folder: MadeFolder,
    field: Child<TextField>,
}

/// What the check of a name Save was pressed on found, on a worker: the
/// app's verdict, then what is at the name ([`PanelMsg::Checked`]).
#[derive(Debug, Clone)]
pub enum Checked {
    /// Nothing there: the name is the answer. (Asked again on a panel
    /// opened again: no question, and no answer.)
    Free,
    /// A plain file there (a link to one followed), asked about
    /// replacing: which one it is.
    Exists(Option<files::Identity>),
    /// The app asks this question first.
    Asked(Card),
    /// The app refuses the name, or what is there isn't a file that can
    /// be replaced (a folder, a pipe or a device, or what couldn't be
    /// looked at), saying why.
    Refused(SharedString),
    /// The app refuses the name, saying why, and proposes this one.
    RefusedAs(SharedString, OsString),
}

/// What is at `path` for a Save panel's check, its links followed: the
/// reason for what isn't a name to save at, or a plain file's identity.
fn at_name(path: &Path) -> Checked {
    let name = files::display_basename(path.file_name().unwrap_or_default());
    let unknown =
        || Checked::Refused(olo_kit_base::tr!("Save couldn’t find out whether “{}” already exists in this folder, so nothing was saved. Choose another name or another folder.", name).into());
    // (What is at the name itself, sorted by that one answer; only a
    // link is followed. Nothing there, or a link to nothing, is free: an
    // app that writes through links refuses that itself, in its check.)
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Checked::Free,
            Err(_) => return unknown(),
        },
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The folder can disappear before the listing or a watch
            // tells the panel. A missing parent leaves no place to save.
            return if path.parent().is_some_and(Path::is_dir) { Checked::Free } else { Checked::Refused(crate::words::tr("The folder no longer exists.").into()) };
        }
        Err(_) => return unknown(),
    };
    if meta.is_file() {
        Checked::Exists(Some(files::Identity::of(&meta)))
    } else if meta.is_dir() {
        Checked::Refused(olo_kit_base::tr!("“{}” is a folder. Choose another name, or open the folder to save in it.", name).into())
    } else {
        Checked::Refused(olo_kit_base::tr!("“{}” isn’t a file, so it can’t be replaced. Choose another name.", name).into())
    }
}

struct RowMenu {
    kind: Option<String>,
    entries: Vec<(PathBuf, bool)>,
}

enum PlaceAction {
    Folder(PathBuf),
    Favorite(PathBuf, bool),
}

pub struct PanelView {
    panel: FilePanel,
    all: Vec<Item>,
    /// Those shown (they match), sorted.
    items: Rc<Vec<Item>>,
    language: &'static str,
    /// The setting used by visible launcher labels, if any depend on it.
    otalk: Option<bool>,
    error: Option<String>,
    loading: bool,
    visit: u64,
    /// A read for this visit is in flight. Changes during that read
    /// ask for one more listing after its result arrives.
    listing: bool,
    relist: bool,
    list: ListModel,
    /// Save's name.
    name: Option<Child<TextField>>,
    /// New Folder's folder, named in its row.
    naming: Option<Naming>,
    /// New Folder's folder is being made on a worker, on this visit.
    making: bool,
    /// The folders being given their names on workers, those of visits that are over too.
    renaming: Vec<Renaming>,
    /// Select or Save was pressed while the folder it chooses is still being made or given its
    /// name: done once it isn't.
    pressed: bool,
    /// A folder New Folder made, to select once the folder is listed again, and whether
    /// its name is to be edited then (it was just made) or not (just named).
    new_folder: Option<(MadeFolder, bool)>,
    /// Whether the folder shown takes new folders (written to).
    writable: bool,
    /// The exact basename of a selected or suggested file, kept until
    /// the field is edited. Its single-line label can differ.
    row_name: Option<OsString>,
    /// Asking whether to replace this existing file (which one it is,
    /// its links followed, when it's a plain one), and whether it is the
    /// question the panel opened again with.
    confirm: Option<(PathBuf, Option<files::Identity>, bool)>,
    /// The app's question up, about this path, and whether it is the one
    /// the panel opened again with.
    card: Option<(Card, PathBuf, bool)>,
    card_scroll: Option<olo_interface::ScrollHandle>,
    card_focus: olo_interface::FocusHandle,
    /// Why the name last checked can't be saved at: shown in place of
    /// the reason the panel opened with, until the name, the folder, the
    /// choices or the row chosen change, or a question is asked.
    refused: Option<SharedString>,
    /// The panel opened again, its question waiting for the notes of its
    /// folder (dropped when the name, the folder or the choices change).
    reopening: Option<(PathBuf, Again)>,
    /// The folder shown, followed as it changes.
    watch: Option<olo_kit_base::watch::Watch>,
    /// The Viewer showing a file for Space, while it is up, and what to
    /// tell it to show next (its stdin).
    look: Option<crate::look::Look>,
    /// The handle the panel's window is exported as, for the look to
    /// open over it (`WindowCx::export_handle`).
    over: Option<String>,
    /// What the menu that's up is for: the kind and the files.
    menu_for: Option<Rc<RowMenu>>,
    /// Go to File or Folder, while it's up.
    go_to: Option<olo_interface::LocalWindow<crate::go_to::GoTo<crate::go_to::Plain>>>,
    /// A path can arrive in one burst, before Go To has the keyboard.
    sending_to_go_to: bool,
    /// The Go To request being checked and whether Save followed it.
    going_to: Option<(u64, bool)>,
    /// Distinguishes successive requests, even for the same path.
    location_request: u64,
    on_done: Option<OnDone>,
    /// The check of a name: each new one, and each change it could be
    /// answering about, counts one on.
    checks: u64,
    /// The check whose answer is waited for, if one is, and what it is
    /// about: its path, whether it runs the app's check, and whether it
    /// is a panel opened again asking (whose free name answers nothing).
    checking_name: Option<u64>,
    checking_what: Option<(PathBuf, bool, bool)>,
    /// The check running on a worker (one at a time), answering or not,
    /// and the latest one waiting for it to end.
    worker: Option<u64>,
    pending: Option<(u64, PathBuf, Option<Check>, bool)>,
    /// Save's name as the panel last took it (`named`).
    last_name: Option<OsString>,
    /// Told once no check is under way ([`PanelView::at_rest`]).
    at_rest: Vec<Box<dyn FnOnce() + Send>>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// Names in the order a person reads them: "file2" before "file10",
/// letters without case.
fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |s: &str| {
        let mut out: Vec<(u8, u64, String)> = Vec::new();
        let mut digits = String::new();
        let mut text = String::new();
        let flush = |out: &mut Vec<(u8, u64, String)>, digits: &mut String, text: &mut String| {
            if !digits.is_empty() {
                out.push((0, digits.parse().unwrap_or(u64::MAX), String::new()));
                digits.clear();
            }
            if !text.is_empty() {
                out.push((1, 0, text.to_lowercase()));
                text.clear();
            }
        };
        for c in s.chars() {
            if c.is_ascii_digit() {
                if !text.is_empty() {
                    flush(&mut out, &mut digits, &mut text);
                }
                digits.push(c);
            } else {
                if !digits.is_empty() {
                    flush(&mut out, &mut digits, &mut text);
                }
                text.push(c);
            }
        }
        flush(&mut out, &mut digits, &mut text);
        out
    };
    key(a).cmp(&key(b)).then_with(|| a.cmp(b))
}

impl PanelView {
    fn new(panel: FilePanel, on_done: OnDone, cx: &mut Cx<Self>) -> PanelView {
        let list = ListModel::new(panel.multiple);
        // The app's last sort can arrive after the first listing. A
        // header clicked in the meantime takes precedence.
        let app = panel.app.clone();
        let view = cx.view_handle();
        olo_app::pool::run(move || {
            if let Some((title, up)) = places::sorted_for(&app)
                && let Some(column) = COLUMNS.iter().position(|c| *c == title)
            {
                view.update(move |v, cx| {
                    if v.list.state().sort.is_none() {
                        v.list.state_mut().sort = Some((column, up));
                        v.refilter(cx);
                    }
                });
            }
        })
        .detach();
        let shown = files::display_basename(&panel.name);
        let row_name = (OsStr::new(&shown) != panel.name.as_os_str()).then(|| panel.name.clone());
        let name = (panel.mode == Mode::Save).then(|| {
            // The name without its extension selected, to type over: a
            // new name keeps the extension that says how it is written.
            let stem = extension_at(&shown).unwrap_or(shown.len());
            let field = text_field(cx, |f| f.name("Save as").trim_pasted_line_endings().with_text(shown));
            field.update(cx, |f, cx| f.set_selection(0..stem, cx));
            // Return saves.
            cx.subscribe(&field, |_: &mut PanelView, e: &TextFieldEvent, cx| match e {
                TextFieldEvent::Entered => cx.send(PanelMsg::Save),
                TextFieldEvent::Changed => cx.send(PanelMsg::Named),
                _ => {}
            });
            field
        });
        // The name (Save) or the list has the keyboard.
        match &name {
            Some(f) => f.focus(cx),
            None => list.focus(cx),
        }
        let dir = panel.dir.clone();
        let exported = cx.messenger();
        cx.export_handle(move |handle| {
            exported.send(PanelMsg::Exported(handle));
        });
        let mut v = PanelView {
            panel,
            all: Vec::new(),
            items: Rc::default(),
            language: crate::words::current().code,
            otalk: None,
            error: None,
            loading: false,
            visit: 0,
            listing: false,
            relist: false,
            list,
            name,
            naming: None,
            making: false,
            renaming: Vec::new(),
            pressed: false,
            new_folder: None,
            writable: false,
            row_name,
            confirm: None,
            card: None,
            card_scroll: None,
            card_focus: olo_interface::FocusHandle::new(),
            refused: None,
            reopening: None,
            watch: None,
            look: None,
            over: None,
            menu_for: None,
            go_to: None,
            sending_to_go_to: false,
            going_to: None,
            location_request: 0,
            on_done: Some(on_done),
            checks: 0,
            checking_name: None,
            checking_what: None,
            worker: None,
            pending: None,
            last_name: None,
            at_rest: Vec::new(),
        };
        v.go(dir, false, cx);
        // A restored question must pass the same name check as Save.
        // Otherwise Return could replace a file outside this folder.
        if let Some(again) = v.panel.again
            && let Some(field) = &v.name
            && v.valid_save_name(field.read(cx).text())
        {
            v.reopening = Some((v.panel.dir.join(&v.panel.name), again));
        }
        v
    }

    /// The question of a panel opened again, asked once the notes of its
    /// folder are in (a card says what the note says).
    fn reopen(&mut self, cx: &mut Cx<Self>) {
        if self.reopening.is_none() || self.loading || self.checking() {
            return;
        }
        let Some((path, again)) = self.reopening.take() else { return };
        let check = match again {
            Again::Question => None,
            Again::Check => Some(self.panel.check.clone().unwrap_or_else(|| Arc::new(|_: &Path, _: &[Choice]| Verdict::Go))),
        };
        self.check(path, check, true, cx);
    }

    /// Runs `done` once the folder is listed and no check of a name is
    /// under way or waiting to run (a panel opened again asks once its
    /// notes are in), at once when that is so: for a test, or an agent,
    /// that waits for what the panel shows, its answer to Save or the
    /// question it opened again with.
    pub fn at_rest(&mut self, done: Box<dyn FnOnce() + Send>) {
        match self.resting() {
            true => done(),
            false => self.at_rest.push(done),
        }
    }

    /// (A worker still out with a check that no longer answers counts:
    /// its answer is about to come.)
    fn resting(&self) -> bool {
        self.checking_name.is_none() && self.worker.is_none() && self.reopening.is_none() && self.going_to.is_none() && !self.loading && !self.listing
    }

    /// A check under way no longer answers: the name, folder, choices or
    /// document changed.
    fn stale(&mut self) {
        self.checks += 1;
        self.checking_what = None;
        self.checking_name = None;
        self.rested();
    }

    fn rested(&mut self) {
        if !self.resting() {
            return;
        }
        for done in self.at_rest.drain(..) {
            done();
        }
    }

    /// `path` looked at on a worker: the app's check (`check`: the one
    /// Save runs; None: only which file is there, for a question asked
    /// again), then whether a file is there and which. Its answer comes
    /// as `PanelMsg::Checked`.
    ///
    /// The same check asked for again while it is under way (Save
    /// pressed again) waits for it. Another, while a worker still runs
    /// one that no longer answers, waits for that worker to end; only
    /// the latest waits.
    fn check(&mut self, path: PathBuf, check: Option<Check>, again: bool, cx: &mut Cx<Self>) {
        let what = (path.clone(), check.is_some(), again);
        if self.checking_name.is_some() && self.checking_what.as_ref() == Some(&what) {
            return;
        }
        self.checks += 1;
        let asked = self.checks;
        self.checking_name = Some(asked);
        self.checking_what = Some(what);
        match self.worker {
            Some(_) => self.pending = Some((asked, path, check, again)),
            None => self.spawn(asked, path, check, cx),
        }
    }

    /// The check `asked` of `path`, on a worker.
    fn spawn(&mut self, asked: u64, path: PathBuf, check: Option<Check>, cx: &mut Cx<Self>) {
        self.worker = Some(asked);
        let choices = self.panel.choices.clone();
        // (An app's question only over a file: anything else at the name
        // is as for any name.)
        let look = move |path: &Path| match check.map_or(Verdict::Go, |check| check(path, &choices)) {
            Verdict::Refuse(why) => Checked::Refused(why),
            Verdict::RefuseAs(why, name) => Checked::RefusedAs(why, name),
            Verdict::Ask(card) => match at_name(path) {
                Checked::Exists(_) => Checked::Asked(card),
                other => other,
            },
            Verdict::Go => at_name(path),
        };
        // (In the kit's own tests the check is made at once, so a test
        // drives Save and reads its answer in one step.)
        #[cfg(test)]
        {
            let checked = look(&path);
            self.checked(asked, path, checked, cx);
        }
        #[cfg(not(test))]
        {
            let to = cx.messenger();
            std::thread::spawn(move || {
                let checked = look(&path);
                to.send(PanelMsg::Checked(asked, path, checked));
            });
        }
    }

    /// What the check `asked` found about `path`, if it still answers.
    /// The worker is free again: the check waiting for it goes.
    fn checked(&mut self, asked: u64, path: PathBuf, checked: Checked, cx: &mut Cx<Self>) {
        if self.worker == Some(asked) {
            self.worker = None;
            if let Some((next, path, check, _)) = self.pending.take()
                && self.checking_name == Some(next)
            {
                self.spawn(next, path, check, cx);
            }
        }
        if self.checking_name != Some(asked) {
            return self.rested();
        }
        self.checking_name = None;
        let again = self.checking_what.take().is_some_and(|(_, _, again)| again);
        match checked {
            Checked::Refused(why) => self.refused = Some(why),
            Checked::RefusedAs(why, name) => {
                self.refused = Some(why);
                self.propose(name, cx);
            }
            Checked::Asked(card) => {
                self.refused = None;
                self.card_scroll = None;
                self.card = Some((card, path, again));
                // The name field leaves the window while the question is up.
                self.card_focus.focus(cx);
            }
            Checked::Exists(replacing) => {
                self.refused = None;
                self.confirm = Some((path, replacing, again));
            }
            // (A question asked again whose file has gone: nothing to
            // ask, and Save to be pressed.)
            Checked::Free if again => {}
            Checked::Free => self.finish(PanelResult::Chosen(path), cx),
        }
        cx.invalidate();
        self.rested();
    }

    fn filter(&self) -> Option<usize> {
        (!self.panel.filters.is_empty()).then_some(self.panel.filter)
    }

    fn matches(&self, it: &Item) -> bool {
        let p = &self.panel;
        // Older automatic backups used the full stop from the Japanese,
        // Chinese or Hindi catalog. Keep that spelling in the result.
        let typed = p.types.is_empty()
            || Path::new(&it.raw_name).extension().is_some_and(|e| p.types.contains(&e.to_string_lossy().to_lowercase()))
            || (p.mode == Mode::Open && p.types.iter().any(|e| e == "olo-backup") && it.name.rsplit_once(['。', '।']).is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("olo-backup")));
        let filtered = p.filters.is_empty() || it.fits & (1 << p.filter) != 0;
        it.is_dir || (p.mode != Mode::Folder && typed && filtered)
    }

    /// Shows the items that match, sorted, the selection kept by name.
    fn refilter(&mut self, cx: &mut Cx<Self>) {
        let sort = self.list.state().sort;
        let mut items: Vec<Item> = self.all.iter().filter(|i| self.matches(i)).cloned().collect();
        // Keep recognized labels in the listing. Mask only the displayed
        // copies, so enabling again needs no I/O for a known launcher.
        let enabled = olo_xdg::experimental::otalk_enabled();
        self.otalk = None;
        for item in items.iter_mut().filter(|it| it.otalk) {
            self.otalk = Some(enabled);
            if !enabled {
                item.label = None;
            } else if item.label.is_none() && !self.listing && !self.relist {
                // The worker read this file with OTalk off. A listing
                // already on its way gets the same check when it arrives.
                self.list_again(cx);
            }
        }
        // Folders first, then by the column chosen (by name until one
        // is): Name, Kind, Size, Modified.
        let (col, asc) = sort.unwrap_or((0, true));
        let mut ordinary = files::kind_names();
        let labels = KindLabel::ALL.map(KindLabel::name);
        let mut kind_name = |item: &Item| item.label.map_or_else(|| ordinary(item.kind), |label| labels[label as usize]);
        items.sort_by(|a, b| {
            let by = match col {
                1 => kind_name(a).cmp(kind_name(b)),
                2 => a.size.cmp(&b.size),
                3 => a.modified.cmp(&b.modified),
                _ => std::cmp::Ordering::Equal,
            }
            .then_with(|| natural(&a.name, &b.name))
            .then_with(|| a.raw_name.cmp(&b.raw_name));
            b.is_dir.cmp(&a.is_dir).then(if asc { by } else { by.reverse() })
        });
        {
            let mut state = self.list.state_mut();
            // A Shift range can run in either direction. A roving cursor
            // can also be on a file outside the selection.
            if state.selected.len() <= 3 {
                state.remap_rows(|old| {
                    let name = &self.items.get(old)?.raw_name;
                    items.iter().position(|it| it.raw_name == *name)
                });
            } else {
                let rows: std::collections::HashMap<_, _> = items.iter().enumerate().map(|(i, it)| (&it.raw_name, i)).collect();
                state.remap_rows(|old| rows.get(&self.items.get(old)?.raw_name).copied());
            }
            state.anchor = state.anchor.or_else(|| state.single());
            state.cursor = state.cursor.or(state.anchor);
        }
        self.list.rows_replaced();
        self.items = Rc::new(items);
        cx.invalidate();
    }

    fn clear_rows(&mut self) {
        self.all.clear();
        self.items = Rc::default();
        self.otalk = None;
        self.clear_row_selection();
    }

    fn clear_row_selection(&mut self) {
        self.menu_for = None;
        self.list.rows_replaced();
        let mut state = self.list.state_mut();
        *state = olo_kit_base::list::ListState { multiple: state.multiple, sort: state.sort, ..Default::default() };
    }

    /// A row index belongs to the listing that installed the handler.
    fn row_action<E: ?Sized + 'static>(&self, cx: &Cx<Self>, message: impl Fn(&E) -> PanelMsg + 'static) -> impl Fn(&E, &mut olo_interface::WindowCx) + 'static {
        let rows = self.items.clone();
        let visit = self.visit;
        cx.listener(move |v, event, cx| {
            if v.visit == visit && Rc::ptr_eq(&rows, &v.items) {
                v.message(message(event), cx);
            }
        })
    }

    fn go(&mut self, dir: PathBuf, remember: bool, cx: &mut Cx<Self>) {
        self.going_to = None;
        // (Remembered as a recent folder off the looper.)
        if remember {
            let d = dir.clone();
            std::thread::spawn(move || places::visited(&d));
        }
        let moved = self.panel.dir != dir;
        if moved {
            self.name_done(true, false, cx);
            // (Select pressed in the folder left isn't of this one.)
            self.pressed = false;
        }
        // (Listing from here: nothing waiting for the panel to rest is
        // told before the new folder is listed.)
        self.loading = true;
        if self.visit != 0 {
            self.panel.initial_files.clear();
        }
        if moved {
            self.clear_rows();
            self.error = None;
            // (A question is about the folder it was asked in.)
            self.card = None;
            self.confirm = None;
            self.refused = None;
            self.reopening = None;
            self.new_folder = None;
            self.stale();
        } else {
            self.clear_row_selection();
        }
        self.visit += 1;
        // (One still being made is of the visit that is over: it is there, and no more.)
        self.making = false;
        self.listing = false;
        self.relist = false;
        self.panel.dir = dir.clone();
        if moved {
            self.changed();
        }
        self.list_again(cx);
        cx.invalidate();
    }

    /// Go to File or Folder (with `typed` in its field already: a `/` or
    /// `~` typed in the list): the one up brought forward, else opened
    /// over the panel, for paths from the folder shown.
    fn open_go_to(&mut self, typed: &str, cx: &mut Cx<Self>) {
        self.sending_to_go_to = true;
        if self.go_to.is_some_and(|w| w.with(cx, |cx| cx.activate_window()).is_some()) {
            return;
        }
        let went = cx.messenger();
        let on_go = Box::new(move |path| {
            went.send(PanelMsg::GoTo(path));
        });
        let (base, text) = (self.panel.dir.clone(), typed.to_owned());
        self.go_to = crate::open_window_here(cx, crate::go_to::window_options(), move |cx| crate::go_to::GoTo::new(base, text, on_go, cx));
    }

    /// Where Go to File or Folder went: a folder shown; a file's folder
    /// shown with the file selected (if this panel lists it), or, to
    /// save, its name taken.
    fn go_to_path(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        self.sending_to_go_to = false;
        self.location_request += 1;
        let request = self.location_request;
        self.going_to = Some((request, false));
        self.panel.initial_files.clear();
        self.clear_row_selection();
        self.card = None;
        self.confirm = None;
        self.reopening = None;
        self.stale();
        cx.invalidate();
        let view = cx.view_handle();
        olo_app::pool::run(move || {
            // Follow links to folders as a double click does.
            let is_dir = path.is_dir();
            view.update(move |v, cx| {
                let Some((_, save)) = v.going_to.take_if(|(id, _)| *id == request) else { return };
                v.went_to(path, is_dir, save, cx);
                v.rested();
            });
        })
        .detach();
    }

    fn went_to(&mut self, path: PathBuf, is_dir: bool, save: bool, cx: &mut Cx<Self>) {
        if is_dir {
            return self.go(path, true, cx);
        }
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return };
        self.go(dir.to_owned(), true, cx);
        match self.panel.mode {
            Mode::Save if self.name.is_some() => {
                self.name_set(name.to_owned(), cx);
                if save {
                    self.save(cx);
                }
            }
            _ => self.panel.initial_files = BTreeSet::from([name.to_owned()]),
        }
    }

    /// Consume the request once. A later directory change must preserve
    /// the user's selection, including clearing it.
    fn select_gone_to(&mut self, cx: &mut Cx<Self>) {
        if self.panel.initial_files.is_empty() {
            return;
        }
        let names = std::mem::take(&mut self.panel.initial_files);
        let mut rows = self.items.iter().enumerate().filter(|(_, item)| !item.is_dir && names.contains(&item.raw_name)).map(|(index, _)| index);
        let Some(first) = rows.next() else { return };
        {
            let mut state = self.list.state_mut();
            state.select(first);
            if state.multiple {
                state.selected.extend(rows);
            }
        }
        self.list.reveal(cx, first);
        self.list.focus(cx);
        self.look_follows();
    }

    /// Lists the folder shown (again), on a worker.
    fn list_again(&mut self, cx: &mut Cx<Self>) {
        if self.listing {
            self.relist = true;
            return;
        }
        self.listing = true;
        let visit = self.visit;
        let dir = self.panel.dir.clone();
        let filters = self.panel.filters.clone();
        let install = self.loading.then(|| (self.watch.take(), cx.view_handle()));
        let send = cx.messenger();
        olo_app::pool::run(move || {
            if let Some((watch, view)) = install {
                if visit == 1 && dir != home() && !dir.is_dir() {
                    view.update(move |v, cx| {
                        if v.visit == visit {
                            v.go(home(), false, cx);
                        }
                    });
                    return;
                }
                // A move of an ancestor leaves the folder itself intact.
                // Follow the path too, and refresh only for this folder.
                let dirs = dir.ancestors().take_while(|p| *p == dir.as_path() || p.parent().is_some()).map(Path::to_owned);
                let shown = dir.clone();
                let changed = send.clone();
                let next = olo_kit_base::watch::watch(dirs, move |paths| {
                    if paths.contains(&shown) {
                        changed.send(PanelMsg::Changed);
                    }
                });
                drop(watch);
                view.update(move |v, _| {
                    if v.visit == visit {
                        v.watch = next;
                    }
                });
            }
            let listed = read(&dir, &filters);
            // (Whether New Folder can make one here, asked with the listing.)
            let can = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dir.as_os_str()))
                // SAFETY: a path held through the call.
                .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } == 0);
            send.send(PanelMsg::Writable(dir.clone(), can));
            send.send(PanelMsg::Listed(visit, dir, listed));
        })
        .detach();
    }

    /// Whether New Folder is offered here (Save and Folder panels), and on.
    fn new_folder_shown(&self) -> bool {
        matches!(self.panel.mode, Mode::Save | Mode::Folder)
    }

    /// `text` to edit, all of it selected, as the name of `folder` in its row.
    fn edit_folder_name(&mut self, folder: MadeFolder, text: String, cx: &mut Cx<Self>) {
        let field = text_field(cx, |f| f.keeps_enter().name("Name"));
        field.update(cx, |f, cx| {
            let all = text.len();
            f.set_text(text, cx);
            f.set_selection(0..all, cx);
        });
        cx.subscribe(&field, |_: &mut PanelView, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Entered) {
                cx.send(PanelMsg::NameDone);
            }
        });
        field.focus(cx);
        self.naming = Some(Naming { folder, field });
        cx.invalidate();
    }

    /// New Folder: "New Folder" ("New Folder 2", …) made in the folder shown, on a worker.
    fn new_folder(&mut self, cx: &mut Cx<Self>) {
        if !self.new_folder_shown() || !self.writable || self.being_named() || self.confirm.is_some() || self.card.is_some() {
            return;
        }
        let (dir, visit) = (self.panel.dir.clone(), self.visit);
        let base = crate::words::tr("New Folder").to_owned();
        self.making = true;
        cx.invalidate();
        cx.work(
            move || {
                (1..=1000u32)
                    .map(|n| if n == 1 { base.clone() } else { format!("{base} {n}") })
                    .find_map(|name| match std::fs::create_dir(dir.join(&name)) {
                        Ok(()) => Some(MadeFolder::at(&dir, name.into()).map_err(|e| e.to_string())),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                        Err(e) => Some(Err(e.to_string())),
                    })
                    .unwrap_or_else(|| Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).to_string()))
            },
            move |made| PanelMsg::FolderMade(visit, made),
        );
    }

    /// Whether New Folder's folder is still to be made, or to have its name: one of this visit,
    /// or the one gone into, where another can't be made till it is known by which name.
    fn being_named(&self) -> bool {
        let to_name = self.new_folder.as_ref().is_some_and(|(_, edit)| *edit);
        self.making || to_name || self.naming.is_some() || self.waits_for_name(&self.panel.dir)
    }

    /// Whether `path` is to be known only once a folder has its name, or one made here has.
    fn waits_for_name(&self, path: &Path) -> bool {
        self.renaming.iter().any(|r| r.visit == self.visit || path.starts_with(&r.from))
    }

    /// The one row selected.
    fn selected_row(&self) -> Option<&Item> {
        self.list.state().single().and_then(|i| self.items.get(i))
    }

    /// The folder New Folder made, once listed: selected, and its name edited (all of it
    /// selected, to type over) if it was just made. One just named that the list leaves out
    /// (its name starts with a dot) is gone into instead, so that Select takes it. A row
    /// chosen since it was named stays chosen.
    fn select_new_folder(&mut self, cx: &mut Cx<Self>) {
        let Some((folder, edit)) = self.new_folder.take() else { return };
        if !edit && self.selected_row().is_some_and(|it| it.raw_name != folder.raw) {
            return;
        }
        let Some(row) = self.items.iter().position(|it| it.is_dir && it.raw_name == folder.raw) else {
            // (A listing begun before it was made, or named, can come after: the next has it.)
            if self.relist {
                self.new_folder = Some((folder, edit));
            } else if !edit {
                self.go(self.panel.dir.join(folder.raw), true, cx);
            }
            return;
        };
        self.list.state_mut().select(row);
        self.list.reveal(cx, row);
        if !edit {
            self.list.focus(cx);
            return cx.invalidate();
        }
        let name = files::display_basename(&folder.raw);
        self.edit_folder_name(folder, name, cx);
    }

    /// A new folder's name edited: taken (`commit`, renamed on a worker, never over what
    /// has the name) or kept. Then, to `choose` it: in Save, the panel goes into it; in
    /// Folder, it stays selected for Select. (Not when the edit ended because the person
    /// chose another row or went to another folder: what they chose stays chosen.)
    fn name_done(&mut self, commit: bool, choose: bool, cx: &mut Cx<Self>) {
        let Some(naming) = self.naming.take() else { return };
        self.refused = None;
        // (The edit's field goes, and with it the keyboard it had: back to where the panel
        // opened with it.)
        if naming.field.is_focused(cx) {
            match &self.name {
                Some(f) => f.focus(cx),
                None => self.list.focus(cx),
            }
        }
        let typed = naming.field.read(cx).text().to_owned();
        let (dir, visit) = (self.panel.dir.clone(), self.visit);
        let folder = naming.folder;
        let kept = !commit || typed.is_empty() || typed == files::display_basename(&folder.raw);
        if kept && !choose {
            return self.folder_named(folder, false, cx);
        }
        // (The name it has: chosen only while that is still the folder that was made.)
        let typed = if kept { files::display_basename(&folder.raw) } else { typed };
        self.renaming.push(Renaming { visit, from: dir.join(&folder.raw) });
        cx.work(
            move || {
                let gone = || Some((crate::words::tr("It isn’t there any more.").to_owned(), false));
                let refused = if kept {
                    None
                } else if typed.contains(['/', '\0']) || typed == "." || typed == ".." {
                    Some((crate::words::tr("A name can’t contain “/”.").to_owned(), true))
                } else {
                    folder.rename(&dir, OsStr::new(&typed)).err().map(|e| match e.kind() {
                        std::io::ErrorKind::AlreadyExists => (olo_kit_base::tr!("There’s already an item named “{}” in this folder.", typed), true),
                        std::io::ErrorKind::NotFound => (crate::words::tr("It isn’t there any more.").to_owned(), false),
                        _ => (crate::words::of_said(&e.to_string()), true),
                    })
                };
                #[cfg(test)]
                tests::meanwhile(&dir, "answered");
                // (The name it has now, by which it is chosen where Select was pressed: only while
                // it is still the folder there. The first name is looked at once for all.)
                let first = folder.look(&dir, &folder.raw);
                let now = if kept || refused.is_some() { first } else { folder.look(&dir, OsStr::new(&typed)) };
                let refused = if now == Some(true) { refused } else { gone() };
                let taken = first == Some(false);
                Named { dir, visit, folder, typed, choose, refused, taken }
            },
            PanelMsg::FolderNamed,
        );
        cx.invalidate();
    }

    /// The new folder has the name typed for it, or not. A name refused is there to edit
    /// again, unless the person has gone on to another row; in another folder, or this one
    /// gone back to, nothing is said of it and it isn't chosen. Select or Save, pressed meanwhile,
    /// is done now: for the folder itself, or one in it, only where that one is known to be, never
    /// for what has its old name since.
    fn folder_renamed(&mut self, named: Named, cx: &mut Cx<Self>) {
        let Named { dir, visit, mut folder, typed, choose, refused, taken } = named;
        let from = dir.join(&folder.raw);
        self.renaming.retain(|r| r.visit != visit || r.from != from);
        let here = visit == self.visit;
        let pressed = std::mem::take(&mut self.pressed);
        // (What it was pressed for, from the folder on, but for the folder just named here.)
        let within = self.chosen().strip_prefix(&from).ok().filter(|_| pressed && !(here && choose)).map(Path::to_owned);
        if let Some((why, again)) = refused {
            // (Another has its name by now: it can't be named again, nor chosen by that.)
            let (why, again) = if again && taken { (crate::words::tr("It isn’t there any more.").to_owned(), false) } else { (why, again) };
            if !here {
                if pressed && (again || within.is_none()) {
                    self.ok(cx);
                } else if pressed {
                    self.refused = Some(why.into());
                    self.clear_row_selection();
                    self.list_again(cx);
                }
                return cx.invalidate();
            }
            self.refused = Some(why.into());
            let still = self.selected_row().is_some_and(|it| it.is_dir && it.raw_name == folder.raw);
            if again && choose && still && self.naming.is_none() {
                self.edit_folder_name(folder, typed, cx);
            } else {
                // (Another has the name by now: Select isn't to take that one for it.)
                if !again && still {
                    self.clear_row_selection();
                }
                self.list.focus(cx);
                self.list_again(cx);
            }
            return cx.invalidate();
        }
        let was = std::mem::replace(&mut folder.raw, typed.into());
        // (Its row by the name it has now, till the folder is listed again. In a folder gone back
        // to, another can have the old name by now, and a row of its own.)
        if here || (dir == self.panel.dir && !taken) {
            for it in self.all.iter_mut().chain(Rc::make_mut(&mut self.items)).filter(|it| it.is_dir && it.raw_name == was) {
                it.name = files::display_basename(&folder.raw);
                it.raw_name.clone_from(&folder.raw);
            }
        }
        if taken && within.is_some() {
            // (Another has the old name: which of them it was pressed for can't be told.)
            self.refused = Some(crate::words::tr("It isn’t there any more.").into());
            self.clear_row_selection();
            self.list_again(cx);
            return cx.invalidate();
        }
        if here {
            self.folder_named(folder, choose, cx);
            if pressed {
                self.ok(cx);
            }
            return;
        }
        let now = |within: &Path| -> PathBuf { dir.join(&folder.raw).components().chain(within.components()).collect() };
        if dir == self.panel.dir {
            self.list_again(cx);
        } else if !taken
            && was != folder.raw
            && let Ok(within) = self.panel.dir.strip_prefix(&from)
        {
            // (Gone into while it was given its name.)
            self.go(now(within), true, cx);
        }
        match within.map(|within| now(&within)).filter(|chosen| *chosen != self.chosen()) {
            // (A row of the folder gone into, which is listed again.)
            Some(chosen) if self.panel.mode == Mode::Folder => {
                if !self.waits_for_name(&chosen) {
                    self.finish(PanelResult::Chosen(chosen), cx);
                }
            }
            _ if pressed => self.ok(cx),
            _ => {}
        }
    }

    /// The new folder, in the folder shown, has its name: to `choose` it, Save goes into it
    /// and Folder selects it, where no other row has been chosen since.
    fn folder_named(&mut self, folder: MadeFolder, choose: bool, cx: &mut Cx<Self>) {
        let choose = choose && self.selected_row().is_none_or(|it| it.raw_name == folder.raw);
        if choose && self.panel.mode == Mode::Save {
            return self.go(self.panel.dir.join(folder.raw), true, cx);
        }
        self.new_folder = choose.then_some((folder, false));
        self.list_again(cx);
        cx.invalidate();
    }

    /// Space: the selected file shown in the Viewer, or (shown already)
    /// put away.
    fn toggle_look(&mut self, path: Option<PathBuf>, cx: &mut Cx<Self>) {
        if self.put_look_away() {
            return;
        }
        let Some(path) = path else { return };
        // Over the panel (else it opens wherever a new window would); its arrows' asks
        // are each a step through the panel's list.
        let steps = cx.messenger();
        self.look = crate::look::Look::open_from_panel(&path, self.over.as_deref(), move |said| match said {
            crate::look::Said::Step(by) => {
                steps.send(PanelMsg::LookStep(by));
            }
            crate::look::Said::NotStarted => tracing::warn!("file panel: couldn't start Viewer"),
        });
        if self.look.is_none() {
            tracing::warn!("file panel: no olo-viewer to look with");
        }
    }

    /// The file selected (one, not a folder), where it is.
    fn selected_file(&self) -> Option<PathBuf> {
        self.list.state().single().and_then(|i| self.items.get(i)).filter(|it| !it.is_dir).map(|it| self.panel.dir.join(&it.raw_name))
    }

    /// The look's arrow: the selection to the file `by` files on (folders
    /// passed over), and the look shown it.
    fn look_step(&mut self, by: isize, cx: &mut Cx<Self>) {
        let Some(at) = self.list.state().single() else { return };
        let mut i = at as isize;
        loop {
            i += by.signum();
            match usize::try_from(i).ok().and_then(|i| self.items.get(i)) {
                None => return,
                Some(it) if it.is_dir => continue,
                Some(_) => break,
            }
        }
        let i = i as usize;
        self.list.state_mut().select(i);
        self.list.reveal(cx, i);
        self.look_follows();
        cx.invalidate();
    }

    /// The look, if it's up, shown what's selected now.
    fn look_follows(&mut self) {
        let Some(path) = self.selected_file() else { return };
        if let Some(look) = &self.look {
            look.show(&path, ());
        }
    }

    /// The Viewer put away, if it was up (and still is).
    fn put_look_away(&mut self) -> bool {
        self.look.take().is_some_and(crate::look::Look::close)
    }

    /// An item's menu (the selection's, the item right-clicked in it):
    /// Quick Look, Open With ▸ (`open_with`), Show in Tracker.
    fn context_menu(&mut self, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let chosen: Vec<Item> = self.list.state().selected.iter().filter_map(|&i| self.items.get(i)).cloned().collect();
        if chosen.is_empty() {
            return;
        }
        self.location_request += 1;
        self.menu_for = None;
        let (visit, request) = (self.visit, self.location_request);
        let entries = chosen.iter().map(|it| (self.panel.dir.join(&it.raw_name), it.is_dir)).collect::<Vec<_>>();
        let view = cx.view_handle();
        // Even a cached list of handlers checks the associations on disk.
        olo_app::pool::run(move || {
            let kind = open_with::kind_of(chosen.iter().map(|it| (it.name.as_str(), it.is_dir)));
            let submenu = kind.as_deref().and_then(open_with::menu);
            view.update(move |v, cx| {
                if v.visit == visit && v.location_request == request && v.on_done.is_some() {
                    v.show_context_menu(at, RowMenu { kind, entries }, submenu, cx);
                }
            });
        })
        .detach();
    }

    fn show_context_menu(&mut self, at: Point<Pixels>, target: RowMenu, submenu: Option<Menu>, cx: &mut Cx<Self>) {
        if !self.menu_items_present(&target) {
            return;
        }
        let mut m = Menu::new("");
        let one_utf8 = target.entries.len() == 1 && target.entries[0].0.to_str().is_some();
        if one_utf8 && !target.entries[0].1 {
            m = m.item("Quick Look", "quick-look");
        }
        if let Some(sub) = submenu {
            m = m.submenu(sub);
        }
        if one_utf8 {
            m = m.separator().item("Show in Tracker", olo_kit_base::tracker::COMMAND);
        }
        let target = Rc::new(target);
        self.menu_for = Some(target.clone());
        let visit = self.visit;
        let chose = cx.listener(move |v, command: &str, cx| {
            if v.visit == visit && v.menu_for.as_ref().is_some_and(|m| Rc::ptr_eq(m, &target)) {
                v.message(PanelMsg::Menu(command.to_owned()), cx);
            }
        });
        menu::context_menu(cx, m, at, chose);
    }

    fn menu_items_present(&self, target: &RowMenu) -> bool {
        let mut missing: HashSet<_> = target.entries.iter().filter_map(|(path, is_dir)| path.file_name().map(|name| (name, *is_dir))).collect();
        for it in self.items.iter() {
            missing.remove(&(it.raw_name.as_os_str(), it.is_dir));
            if missing.is_empty() {
                return true;
            }
        }
        false
    }

    fn menu_chose(&mut self, command: &str, cx: &mut Cx<Self>) {
        let Some(target) = self.menu_for.take() else { return };
        if !self.menu_items_present(&target) {
            return;
        }
        match command {
            "quick-look" => self.toggle_look(target.entries.first().map(|(path, _)| path.clone()), cx),
            olo_kit_base::tracker::COMMAND => {
                if let Some((p, _)) = target.entries.first()
                    && p.to_str().is_some()
                {
                    let path = p.clone();
                    olo_app::pool::run(move || {
                        if let Err(e) = olo_kit_base::tracker::open(&path) {
                            tracing::warn!("file panel: show in Tracker: {e}");
                        }
                    })
                    .detach();
                }
            }
            c if open_with::is_command(c) => {
                if let Some(kind) = &target.kind {
                    open_with::run(c, kind.clone(), target.entries.iter().map(|(path, _)| path.clone()).collect());
                }
            }
            _ => {}
        }
    }

    /// The items an Open panel can confirm, as paths.
    fn selected_files(&self) -> Vec<PathBuf> {
        self.list.state().selected.iter().filter_map(|&i| self.items.get(i)).filter(|it| !it.is_dir || self.panel.pick_folders).map(|it| self.panel.dir.join(&it.raw_name)).collect()
    }

    /// The answer for an Open panel choosing `paths`.
    fn opened(&self, paths: Vec<PathBuf>) -> Option<PanelResult> {
        match (self.panel.multiple, paths.len()) {
            (_, 0) => None,
            (true, _) => Some(PanelResult::Several(paths)),
            (false, _) => paths.into_iter().next().map(PanelResult::Chosen),
        }
    }

    fn save_name<'a>(&'a self, text: &'a str) -> &'a OsStr {
        self.row_name.as_deref().unwrap_or_else(|| OsStr::new(text))
    }

    fn valid_save_name(&self, text: &str) -> bool {
        (self.row_name.is_some() || !text.trim().is_empty()) && !self.save_name(text).as_encoded_bytes().iter().any(|&byte| matches!(byte, b'/' | 0))
    }

    /// Save: the path, or ask first if it exists (or the app's question).
    /// While a question is up, its answer (Return answers it).
    fn save(&mut self, cx: &mut Cx<Self>) {
        if let Some((_, save)) = &mut self.going_to {
            *save = true;
            return;
        }
        if self.card.is_some() || self.confirm.is_some() {
            return self.replace(true, cx);
        }
        // (The format the name says, however the name got there.)
        self.named(cx);
        if self.checking() {
            return;
        }
        let Some(field) = &self.name else { return };
        let text = field.read(cx).text();
        if !self.valid_save_name(text) {
            return;
        }
        let mut name = self.save_name(text).to_owned();
        // A format whose files are told by their names: a name without
        // one of its extensions gets the first, in the field first.
        if let Some(ext) = self.format_extensions().filter(|e| e.added && !extension_of(&name).is_some_and(|x| e.extensions.contains(&x))).and_then(|e| e.extensions.first().cloned()) {
            let suffix = format!(".{ext}");
            let shown = format!("{text}{suffix}");
            name.push(suffix);
            field.update(cx, |f, cx| f.set_text(shown, cx));
            if self.row_name.is_some() {
                self.row_name = Some(name.clone());
            }
            // (The name as the panel took it: Save pressed again with
            // nothing typed is the same check.)
            self.last_name = Some(name.clone());
        }
        // (The app's check and the file there are looked at on a worker:
        // a folder on a slow disk doesn't hold the panel.)
        let path = self.panel.dir.join(&name);
        let check = self.panel.check.clone().unwrap_or_else(|| Arc::new(|_: &Path, _: &[Choice]| Verdict::Go));
        self.check(path, Some(check), false, cx);
    }

    /// A question's answer: the path, or the fields back as they were.
    fn replace(&mut self, yes: bool, cx: &mut Cx<Self>) {
        // (Not while what the note says is being worked out: the answer
        // is checked against the note.)
        if yes && self.checking() {
            return;
        }
        let (card, confirm) = (self.card.take(), self.confirm.take());
        match (yes, card, confirm) {
            (true, Some((card, path, again)), _) => self.answer(PanelResult::Chosen(path), None, Some(card.tag), again, cx),
            (true, None, Some((path, replacing, again))) => self.answer(PanelResult::Chosen(path), replacing, None, again, cx),
            // (Its Cancel, clicked, had the keyboard and is gone: the name
            // takes it back, for typing and Escape.)
            (false, card, confirm) => {
                if (card.is_some() || confirm.is_some())
                    && let Some(f) = &self.name
                {
                    f.focus(cx);
                }
                cx.invalidate();
            }
            _ => cx.invalidate(),
        }
    }

    /// Whether Save waits for the note of the format chosen: it is being
    /// worked out, or the notes the panel has are another folder's.
    fn checking(&self) -> bool {
        if self.going_to.is_some() {
            return true;
        }
        if self.panel.notes.is_empty() {
            return false;
        }
        self.panel.notes_dir.as_ref() != Some(&self.panel.dir) || self.chosen_format().is_some_and(|id| self.panel.notes.iter().any(|(o, n)| *o == id && matches!(n, Note::Checking(_))))
    }

    /// The note shown for the format chosen.
    fn note_shown(&self) -> Option<Note> {
        let id = self.chosen_format()?;
        self.panel.notes.iter().find(|(o, _)| *o == id).map(|(_, n)| n.clone())
    }

    /// The id of the format chosen.
    fn chosen_format(&self) -> Option<String> {
        let (i, _) = self.panel.format.as_ref()?;
        self.panel.choices.get(*i).map(|ch| ch.value.clone())
    }

    /// The extensions of the format chosen.
    fn format_extensions(&self) -> Option<Extensions> {
        let id = self.chosen_format()?;
        let (_, all) = self.panel.format.as_ref()?;
        all.iter().find(|e| e.option == id).cloned()
    }

    /// The format chosen in the pop-up: the name given its extension in
    /// place of another format's (or after its own, when it has none of
    /// theirs). A caret or a selection in the name before it stays; one
    /// that reached into the extension ends at the name's end.
    fn format_chosen(&mut self, cx: &mut Cx<Self>) {
        let (Some(field), Some(ext), Some((_, all))) = (&self.name, self.format_extensions(), self.panel.format.clone()) else { return };
        let Some(new) = ext.extensions.first() else { return };
        let (name, selected) = {
            let f = field.read(cx);
            (f.text().to_owned(), f.selection())
        };
        let current = extension_of(self.save_name(&name));
        if current.as_ref().is_some_and(|x| ext.extensions.contains(x)) {
            return;
        }
        let known = current.is_some_and(|x| all.iter().any(|e| e.extensions.contains(&x)));
        let stem = if known { extension_at(&name).unwrap_or(name.len()) } else { name.len() };
        let renamed = format!("{}.{new}", &name[..stem]);
        let end = renamed.len();
        let keep = |at: usize| if at <= stem { at } else { end };
        field.update(cx, |f, cx| {
            f.set_text(renamed, cx);
            f.set_selection(keep(selected.start)..keep(selected.end), cx);
        });
        if let Some(raw) = &mut self.row_name {
            if known {
                *raw = Path::new(raw).with_extension(new).into_os_string();
            } else {
                raw.push(format!(".{new}"));
            }
        }
    }

    /// Save's name changed, typed or set from the list or Go to File or
    /// Folder: a question about another name goes, and a name with a
    /// format's extension chooses that format.
    fn named(&mut self, cx: &mut Cx<Self>) {
        let Some(field) = &self.name else { return };
        let name = self.save_name(field.read(cx).text()).to_owned();
        // (Save presses it again: only a new name makes a check under
        // way stale.)
        if self.last_name.as_ref() != Some(&name) {
            self.last_name = Some(name.clone());
            self.refused = None;
            self.reopening = None;
            self.stale();
            cx.invalidate();
        }
        let path = self.panel.dir.join(&name);
        if self.card.as_ref().is_some_and(|(_, asked, _)| *asked != path) || self.confirm.as_ref().is_some_and(|(asked, _, _)| *asked != path) {
            self.card = None;
            self.confirm = None;
            cx.invalidate();
        }
        let Some((i, all)) = self.panel.format.clone() else { return };
        let Some(x) = extension_of(&name) else { return };
        let Some(e) = all.iter().find(|e| e.extensions.contains(&x)) else { return };
        if let Some(ch) = self.panel.choices.get_mut(i)
            && ch.value != e.option
        {
            ch.value = e.option.clone();
            self.changed();
            cx.invalidate();
        }
    }

    /// `name` put in Save's field by the app's check that refused the one
    /// typed or opened from the list (`Verdict::RefuseAs`), its stem
    /// selected to type over. The refusal stays until the name changes
    /// again.
    fn propose(&mut self, name: OsString, cx: &mut Cx<Self>) {
        let Some(field) = &self.name else { return };
        let shown = files::display_basename(&name);
        let stem = extension_at(&shown).unwrap_or(shown.len());
        // (The name it is now: taken as it, the refusal isn't cleared.)
        self.row_name = (OsStr::new(&shown) != name.as_os_str()).then(|| name.clone());
        self.last_name = Some(name);
        field.update(cx, |f, cx| {
            f.set_text(shown, cx);
            f.set_selection(0..stem, cx);
        });
        // (The keyboard goes to the name, from the list too, so Return
        // saves the name proposed and typing replaces its stem.)
        field.focus(cx);
        self.named(cx);
    }

    /// Put the basename in the Save field and keep its exact bytes.
    fn name_set(&mut self, name: OsString, cx: &mut Cx<Self>) {
        if let Some(field) = &self.name {
            let shown = files::display_basename(&name);
            self.row_name = Some(name);
            field.update(cx, |f, cx| {
                f.set_text(shown, cx);
                f.caret_to_end(cx);
            });
        }
        self.named(cx);
    }

    /// The app told of the folder and the choices, when it asked to be.
    fn changed(&self) {
        if let Some(on_change) = &self.panel.on_change {
            on_change(&self.panel.dir, &self.panel.choices);
        }
    }

    /// Answers, then closes the window it's in.
    fn finish(&mut self, result: PanelResult, cx: &mut Cx<Self>) {
        self.answer(result, None, None, false, cx);
    }

    fn answer(&mut self, result: PanelResult, replacing: Option<files::Identity>, card: Option<String>, again: bool, cx: &mut Cx<Self>) {
        let Some(f) = self.on_done.take() else { return };
        self.put_look_away();
        let size = cx.viewport_size();
        let note = self.note_shown();
        f(Answer {
            result,
            filter: self.filter(),
            choices: self.panel.choices.clone(),
            dir: self.panel.dir.clone(),
            replacing,
            card,
            again,
            note,
            size: (f32::from(size.width), f32::from(size.height)),
        });
        cx.close_window();
    }

    fn open_row(&mut self, row: usize, cx: &mut Cx<Self>) {
        let Some(it) = self.items.get(row).cloned() else { return };
        if it.is_dir {
            let d = self.panel.dir.join(&it.raw_name);
            self.go(d, true, cx);
        } else if self.panel.mode == Mode::Open {
            // The row opened, with the rest selected if it's one of them.
            let mut paths = self.selected_files();
            let path = self.panel.dir.join(&it.raw_name);
            if !paths.contains(&path) {
                paths = vec![path];
            }
            if let Some(r) = self.opened(paths) {
                self.finish(r, cx);
            }
        } else if self.panel.mode == Mode::Save {
            // (A file opened is a new answer: never the yes to a question
            // up about another.)
            self.card = None;
            self.confirm = None;
            self.name_set(it.raw_name, cx);
            self.save(cx);
        }
    }

    /// The folder Select answers with: the row selected, the new folder just named though the
    /// list hasn't it yet, or the folder shown.
    fn picked(&self) -> PathBuf {
        let named = self.new_folder.as_ref().map(|(folder, _)| &folder.raw);
        let name = self.selected_row().map(|it| &it.raw_name).or(named);
        name.map_or_else(|| self.panel.dir.clone(), |name| self.panel.dir.join(name))
    }

    /// The folder Select takes, or the one Save saves in.
    fn chosen(&self) -> PathBuf {
        if self.panel.mode == Mode::Folder { self.picked() } else { self.panel.dir.clone() }
    }

    fn ok(&mut self, cx: &mut Cx<Self>) {
        if self.going_to.is_some() && self.panel.mode != Mode::Save {
            return;
        }
        // (A new folder's name being edited is taken first: the folder is then chosen as
        // named. One being given its name is chosen by that, once it has it; one made and not
        // in the list yet has the name it was made with.)
        if let Some((folder, _)) = self.new_folder.take_if(|(_, edit)| *edit) {
            self.clear_row_selection();
            let name = files::display_basename(&folder.raw);
            self.edit_folder_name(folder, name, cx);
        }
        if self.naming.is_some() {
            return self.name_done(true, true, cx);
        }
        // (One not made yet too: never the folder shown, or the row chosen before it. What has
        // nothing to do with a folder still being named elsewhere doesn't wait for it.)
        let chosen = self.chosen();
        if self.making || self.waits_for_name(&chosen) {
            self.pressed = true;
            return;
        }
        match self.panel.mode {
            Mode::Save => self.save(cx),
            Mode::Folder if self.loading => {
                self.pressed = true;
                // A refused rename can leave us at the same path after its listing was set aside.
                if !self.listing {
                    self.list_again(cx);
                }
            }
            Mode::Folder if self.error.is_some() => {}
            Mode::Folder => self.finish(PanelResult::Chosen(chosen), cx),
            Mode::Open => {
                let files = self.selected_files();
                let single = self.list.state().single().and_then(|i| self.items.get(i)).cloned();
                if !files.is_empty() {
                    if let Some(r) = self.opened(files) {
                        self.finish(r, cx);
                    }
                } else if let Some(it) = single
                    && it.is_dir
                {
                    let d = self.panel.dir.join(&it.raw_name);
                    self.go(d, true, cx);
                }
            }
        }
    }

    /// The folder pop-up: the folders it is in, the standard ones,
    /// favourites (this one added or taken away) and the ones gone to
    /// lately.
    fn places_menu(&self, standard: Vec<(String, PathBuf)>, saved: places::Places) -> (Menu, Vec<PlaceAction>) {
        let dir = &self.panel.dir;
        let mut menu = Menu::new("");
        let mut targets = Vec::new();
        let mut command = |target| {
            let command = targets.len().to_string();
            targets.push(target);
            command
        };
        for a in dir.ancestors().skip(1) {
            menu = menu.item(places::label(a), command(PlaceAction::Folder(a.to_owned()))).icon("folder");
        }
        menu = menu.separator();
        for (label, d) in standard {
            let icon = if d == home() { "home" } else { "folder" };
            menu = menu.item(label, command(PlaceAction::Folder(d))).icon(icon);
        }
        let mut favorites = Menu::new("Favorites");
        for f in &saved.favorites {
            favorites = favorites.item(places::label(f), command(PlaceAction::Folder(f.clone()))).icon("folder");
        }
        let favorite = saved.favorites.contains(dir);
        if !saved.favorites.is_empty() {
            favorites = favorites.separator();
        }
        let here = places::label(dir);
        let change = command(PlaceAction::Favorite(dir.clone(), !favorite));
        favorites = if favorite { favorites.item(format!("Remove “{here}” from Favorites"), change) } else { favorites.item(format!("Add “{here}” to Favorites"), change) };
        menu = menu.separator().submenu(favorites);
        let recent: Vec<&PathBuf> = saved.recent.iter().filter(|r| *r != dir).collect();
        if !recent.is_empty() {
            let mut sub = Menu::new("Recent Folders");
            for r in recent {
                sub = sub.item(places::label(r), command(PlaceAction::Folder(r.clone()))).icon("folder");
            }
            menu = menu.submenu(sub);
        }
        (menu, targets)
    }

    fn chose_place(&mut self, action: &PlaceAction, cx: &mut Cx<Self>) {
        match action {
            PlaceAction::Folder(dir) => self.go(dir.clone(), true, cx),
            PlaceAction::Favorite(dir, on) => {
                let (dir, on) = (dir.clone(), *on);
                std::thread::spawn(move || places::set_favorite(&dir, on));
            }
        }
    }
}

impl View for PanelView {
    type Message = PanelMsg;

    fn message(&mut self, message: PanelMsg, cx: &mut Cx<Self>) {
        match message {
            PanelMsg::Changed => self.list_again(cx),
            PanelMsg::Listed(visit, dir, listed) => {
                if self.visit != visit || self.panel.dir != dir {
                    return;
                }
                self.listing = false;
                // A read at the old path may fail or miss the selected child after a rename.
                // Keep Select and its row until FolderNamed tells us which path to list.
                if self.panel.mode == Mode::Folder && self.pressed && self.renaming.iter().any(|r| dir.starts_with(&r.from)) {
                    self.loading = true;
                    self.relist = false;
                    return;
                }
                // A rename in this visit can still need Select after a valid listing.
                let select = self.panel.mode == Mode::Folder && self.loading && !self.waits_for_name(&dir) && std::mem::take(&mut self.pressed);
                self.loading = false;
                match listed {
                    Ok(items) => {
                        self.all = items;
                        self.error = None;
                        self.refilter(cx);
                        self.select_gone_to(cx);
                        self.select_new_folder(cx);
                        if select {
                            self.ok(cx);
                        }
                    }
                    Err(e) => {
                        self.clear_rows();
                        self.error = Some(e);
                        self.panel.initial_files.clear();
                        self.new_folder = None;
                    }
                }
                self.reopen(cx);
                if std::mem::take(&mut self.relist) {
                    self.list_again(cx);
                }
                cx.invalidate();
                self.rested();
            }
            PanelMsg::GoTo(path) => self.go_to_path(path, cx),
            PanelMsg::NewFolder => self.new_folder(cx),
            // (Gone to another folder since, and back or not: it is there, and no more.)
            PanelMsg::FolderMade(visit, _) if visit != self.visit => {}
            PanelMsg::FolderMade(_, made) => {
                self.making = false;
                let pressed = std::mem::take(&mut self.pressed);
                match made {
                    Ok(folder) => {
                        self.refused = None;
                        self.new_folder = Some((folder, true));
                        self.list_again(cx);
                        if pressed {
                            self.ok(cx);
                        }
                    }
                    Err(why) => {
                        self.refused = Some(olo_kit_base::tr!("Couldn’t make a folder here: {}", why).into());
                        cx.invalidate();
                    }
                }
            }
            PanelMsg::NameDone => self.name_done(true, true, cx),
            PanelMsg::FolderNamed(named) => self.folder_renamed(named, cx),
            PanelMsg::Writable(dir, can) => {
                if dir == self.panel.dir && self.writable != can {
                    self.writable = can;
                    cx.invalidate();
                }
            }
            PanelMsg::LookStep(by) => self.look_step(by, cx),
            PanelMsg::Exported(handle) => self.over = handle,
            PanelMsg::Sorted => {
                // Kept for the app's next panel, off the looper.
                if let Some((column, up)) = self.list.state().sort
                    && let Some(title) = COLUMNS.get(column)
                {
                    let app = self.panel.app.clone();
                    std::thread::spawn(move || places::sorted(&app, title, up));
                }
                self.refilter(cx)
            }
            PanelMsg::Selected => {
                self.location_request += 1;
                self.going_to = None;
                // (A name being edited is taken when another row is chosen, as Tracker's.)
                if self.naming.as_ref().is_some_and(|n| self.selected_row().is_none_or(|it| it.raw_name != n.folder.raw)) {
                    self.name_done(true, false, cx);
                }
                // A look up follows the selection.
                self.look_follows();
                // Save: a file chosen gives its name.
                let picked = self.list.state().single().and_then(|i| self.items.get(i)).filter(|it| !it.is_dir).cloned();
                if self.panel.mode == Mode::Save && self.name.is_some() {
                    match picked {
                        Some(it) => self.name_set(it.raw_name, cx),
                        // (A folder chosen, or none: the question about a
                        // file goes, asked or waiting to be, and a check
                        // under way no longer answers. The name and the
                        // format stay.)
                        None if self.card.is_some() || self.confirm.is_some() || self.checking_name.is_some() || self.refused.is_some() || self.reopening.is_some() => {
                            self.card = None;
                            self.confirm = None;
                            self.refused = None;
                            self.reopening = None;
                            self.stale();
                        }
                        None => {}
                    }
                }
                self.rested();
                cx.invalidate();
            }
            PanelMsg::Open(row) => self.open_row(row, cx),
            PanelMsg::Context(at) => self.context_menu(at, cx),
            PanelMsg::Menu(command) => self.menu_chose(&command, cx),
            PanelMsg::PathMenu(at) => {
                self.location_request += 1;
                let request = self.location_request;
                let visit = self.visit;
                let view = cx.view_handle();
                olo_app::pool::run(move || {
                    let mut saved = places::load();
                    saved.favorites.retain(|p| p.is_dir());
                    saved.recent.retain(|p| p.is_dir());
                    let standard = places::standard();
                    view.update(move |v, cx| {
                        if v.visit != visit || v.location_request != request {
                            return;
                        }
                        let (menu, targets) = v.places_menu(standard, saved);
                        let chose = cx.listener(move |v, choice: &str, cx| {
                            if v.visit == visit
                                && let Some(action) = choice.parse::<usize>().ok().and_then(|i| targets.get(i))
                            {
                                v.chose_place(action, cx);
                            }
                        });
                        menu::popup(cx, menu, at, Corner::BottomLeft, chose);
                    });
                })
                .detach();
            }
            PanelMsg::Home => self.go(home(), true, cx),
            PanelMsg::Choice(i, value) => {
                if let Some(ch) = self.panel.choices.get_mut(i) {
                    ch.value = value;
                }
                // (A question was asked with the choices as they were.)
                self.card = None;
                self.confirm = None;
                self.refused = None;
                self.reopening = None;
                self.stale();
                if self.panel.format.as_ref().is_some_and(|(f, _)| *f == i) {
                    self.format_chosen(cx);
                }
                self.changed();
                cx.invalidate();
            }
            PanelMsg::Named => {
                self.location_request += 1;
                self.going_to = None;
                self.row_name = None;
                self.named(cx);
                self.rested();
            }
            PanelMsg::Reason(reason) => {
                self.panel.reason = Some(reason);
                cx.invalidate();
            }
            PanelMsg::Checked(asked, path, checked) => self.checked(asked, path, checked, cx),
            PanelMsg::Notes(notes, dir) => {
                // (A question is answered with the note shown: it goes,
                // back to the fields, when the note for the format chosen
                // changes, and is asked again when Save is.)
                let shown = self.note_shown();
                self.panel.notes = notes;
                self.panel.notes_dir = Some(dir);
                // (A check under way answers for the note it began with
                // too: it no longer answers, and a panel opened again
                // asks once the notes are ready again.)
                if (self.card.is_some() || self.confirm.is_some() || self.checking_name.is_some()) && self.note_shown() != shown {
                    if let (Some(_), Some((path, check, true))) = (self.checking_name, self.checking_what.clone()) {
                        self.reopening = Some((path, if check { Again::Check } else { Again::Question }));
                    }
                    self.card = None;
                    self.confirm = None;
                    self.stale();
                    if let Some(f) = &self.name {
                        f.focus(cx);
                    }
                }
                self.reopen(cx);
                cx.invalidate();
            }
            PanelMsg::Filter(k) => {
                self.panel.filter = k;
                self.refilter(cx);
            }
            PanelMsg::Save => self.save(cx),
            PanelMsg::Replace(yes) => self.replace(yes, cx),
            PanelMsg::Cancel => self.finish(PanelResult::Cancelled, cx),
            PanelMsg::Ok => self.ok(cx),
        }
    }

    fn window_activated(&mut self, active: bool, _: &mut Cx<Self>) {
        if !active {
            self.location_request += 1;
            self.sending_to_go_to = false;
        }
    }

    /// Answered Cancelled if the window goes before an answer.
    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.put_look_away();
        if let Some(f) = self.on_done.take() {
            f(Answer {
                result: PanelResult::Cancelled,
                filter: self.filter(),
                choices: self.panel.choices.clone(),
                dir: self.panel.dir.clone(),
                replacing: None,
                card: None,
                again: false,
                note: None,
                size: self.panel.size.unwrap_or(PANEL_SIZE),
            });
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let language = crate::words::current().code;
        let launchers = self.otalk.is_some_and(|shown| shown != olo_xdg::experimental::otalk_enabled());
        if self.language != language || launchers {
            self.language = language;
            if launchers || matches!(self.list.state().sort, Some((1, _))) {
                self.refilter(cx);
            }
        }
        let width = f32::from(cx.viewport_size().width) - 2.0 * m::WINDOW_INSET;

        // Top: where we are (a pop-up of the enclosing folders) and Home.
        let home_w = crate::widgets::button_width("Home", false).max(64.0);
        let path_w = width - home_w - m::SPACING;
        let dir = self.panel.dir.clone();
        let title: SharedString = dir.file_name().map_or_else(|| "/".to_string(), files::display_basename).into();
        let icon = if dir == home() { "home" } else { "folder" };
        let path_button = Button::new("").id("panel-path").min_width(path_w).on_click(cx.listener(|_: &mut Self, _: &ClickEvent, cx| {
            let at = cx.listener_bounds();
            cx.send(PanelMsg::PathMenu(at));
        }));
        let look = style::key((title.clone(), icon));
        let path_face = canvas(move |g, b| {
            let p = theme::palette();
            let ir = style::snap_centred(g, point(b.left() + px(16.0), b.center().y), 16.0, 16.0);
            icons::paint(g, ir, icon);
            style::label(g, ir.right() + px(m::TIGHT * 2.0), b.center().y, style::Align::Left, title.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::c(p.control_text));
            // A small down arrow at the right of the pop-up.
            let (ax, ay) = (b.right() - px(14.0), b.center().y);
            let mut path = PathBuilder::fill();
            path.move_to(point(ax - px(4.0), ay - px(2.0)));
            path.line_to(point(ax + px(4.0), ay - px(2.0)));
            path.line_to(point(ax, ay + px(2.0)));
            path.close();
            if let Ok(path) = path.build() {
                g.paint_path(path, style::c(p.control_text));
            }
        })
        .paint_key(look)
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full();
        let top =
            div().flex().gap(px(m::SPACING)).child(div().relative().child(path_button).child(path_face)).child(Button::new("Home").min_width(home_w).on_click(cx.msg::<ClickEvent>(PanelMsg::Home)));

        // Give Name at least 120 pt. Kind gives up its extra room first.
        let (size_w, modified_w) = (size_width().max(72.0), modified_width());
        let room = (width - size_w - modified_w - SCROLL_BAR - 6.0).floor();
        let kind_w = kind_width().min((room - 120.0).max(96.0));
        let name_w = (room - kind_w).max(120.0);
        let columns = [Column::new(COLUMNS[0], name_w), Column::new(COLUMNS[1], kind_w), Column::new(COLUMNS[2], size_w).right(), Column::new(COLUMNS[3], modified_w)];
        let message = match (&self.error, self.loading) {
            (Some(e), _) => e.clone(),
            (None, true) => String::new(),
            (None, false) => crate::words::tr("No items").to_owned(),
        };
        // (A new folder's name being edited: the field over its name, inside the cell.)
        let naming = self.naming.as_ref().and_then(|n| {
            let row = self.items.iter().position(|it| it.is_dir && it.raw_name == n.folder.raw)?;
            let cell = self.list.cell_bounds(&columns, row, 0);
            let left = px(m::CELL_INSET + 16.0 + m::CELL_INSET - 4.0);
            // Use equal whole-pixel insets so the editor shares the row’s text baseline.
            let scale = cx.scale_factor();
            let inset = px(style::line_pixels(scale) / scale);
            let frame = canvas(|g, b| {
                let p = theme::palette();
                style::fill_rect(g, b, style::c(p.document_background));
                style::frame_rect(g, b, style::c(p.keyboard_navigation));
            })
            .absolute()
            .inset_0();
            let field = div()
                .absolute()
                .left(left)
                .top(inset)
                .bottom(inset)
                .w(cell.size.width - left - px(1.0))
                .child(frame)
                .child(div().absolute().left(px(4.0)).right(px(1.0)).top_0().bottom_0().child(&n.field));
            Some((row, field))
        });
        let list = ColumnListView::new(cx, "file-panel", &self.list, columns, self.items.len(), |v: &PanelView, cell, g| {
            let Some(it) = v.items.get(cell.row) else { return };
            match cell.column {
                0 => {
                    let ir = style::snap_centred(g, point(cell.bounds.left() + px(m::CELL_INSET + 8.0), cell.bounds.center().y), 16.0, 16.0);
                    icons::paint(g, ir, if it.is_dir { "folder" } else { it.kind.icon() });
                    if v.naming.as_ref().is_some_and(|n| it.is_dir && n.folder.raw == it.raw_name) {
                        return;
                    }
                    // (Read by agents too, whole, as the row's name.)
                    cell.bounds = Bounds::from_corners(point(ir.right(), cell.bounds.top()), cell.bounds.bottom_right());
                    let inset = px(m::CELL_INSET);
                    let text = SharedString::from(it.name.clone());
                    style::label_distinct_name(
                        g,
                        cell.bounds.left() + inset,
                        cell.bounds.center().y,
                        cell.align,
                        text.clone(),
                        style::PLAIN_SIZE,
                        style::ui_font(FontWeight::NORMAL),
                        cell.text_color,
                        cell.bounds.size.width - inset * 2.0,
                        Some(&it.difference),
                    );
                    cell.say(text);
                }
                1 => cell.text(g, it.label.map_or_else(|| it.kind.display_name(), KindLabel::name)),
                2 if !it.is_dir => cell.text(g, files::format_size(it.size)),
                2 => cell.text(g, "—"),
                _ => cell.text(g, files::format_time(it.modified)),
            }
        })
        .row_key(|v: &PanelView, row| {
            v.items.get(row).map_or(0, |it| {
                style::key((&it.raw_name, it.difference.key(), it.is_dir, it.size, it.modified, it.label, files::time_format(), v.naming.as_ref().is_some_and(|n| n.folder.raw == it.raw_name)))
            })
        })
        .type_select(|v: &PanelView, row| v.items.get(row).map(|it| SharedString::from(it.name.clone())).unwrap_or_default())
        .empty_text(message)
        .on_open(self.row_action(cx, |row: &usize| PanelMsg::Open(*row)))
        .on_context(self.row_action(cx, |(_, at): &(usize, Point<Pixels>)| PanelMsg::Context(*at)))
        .on_select(self.row_action(cx, |_: &()| PanelMsg::Selected))
        .on_sort(self.row_action(cx, |_: &()| PanelMsg::Sorted));
        let list = match naming {
            Some((row, field)) => list.over_cell(row, 0, field),
            None => list,
        };

        let mut panel = div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).child(top).child(div().flex_1().min_h_0().child(list));

        // The app's question, when one is up: it stands in for the whole
        // of the bottom (the reason, the fields, the note and the buttons).
        if let Some((card, _, _)) = &self.card {
            let tone = if card.warning { crate::widgets::Tone::Warning } else { crate::widgets::Tone::Note };
            let actions = crate::widgets::button_row()
                .child(Button::new("Cancel").on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(false))))
                .child(Button::new(card.action.clone()).default(true).enabled(!self.checking()).on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(true))));
            // Keep the folder menu and at least two file rows above the question.
            let above = 2.0 * (m::WINDOW_INSET + m::SPACING) + m::CONTROL_HEIGHT + crate::widgets::list_height(2, m::LIST_ROW, true);
            let room = (width, f32::from(cx.viewport_size().height) - above);
            panel = panel.child(crate::widgets::banner::panel_card(tone, card.title.clone(), card.detail.clone(), actions, room, &mut self.card_scroll));
            return self.keys(panel.track_focus(&self.card_focus), cx);
        }

        // Bottom: why it opened, the name (Save), the format and its note,
        // the app's choices and the buttons (with the Show pop-up).
        let slash = self.name.as_ref().is_some_and(|f| self.save_name(f.read(cx).text()).as_encoded_bytes().contains(&b'/'));
        let refused = if slash { Some(Reason::Refused(crate::words::tr("A name can’t contain “/”.").into())) } else { self.refused.clone().map(Reason::Refused) };
        match refused.as_ref().or(self.panel.reason.as_ref()) {
            Some(Reason::Says(why)) => panel = panel.child(StringView::new(why.clone()).wrap(true)),
            Some(Reason::Refused(why)) => panel = panel.child(crate::widgets::inline_error(why.clone())),
            None => {}
        }
        let show = self.panel.filters.len() > 1 && self.panel.mode != Mode::Folder;
        let font = style::ui_font(FontWeight::NORMAL);
        // (With a format, its label and the name's share one divider: both
        // controls start at the same x.)
        let formats = self.panel.format.is_some();
        // (Measured as shown: the kit's own labels in the person's
        // language, an app's choices' as it gave them.)
        let labels: Vec<SharedString> = self
            .panel
            .choices
            .iter()
            .filter(|ch| !ch.options.is_empty())
            .map(|ch| crate::words::of(ch.label.clone()))
            .chain(show.then(|| crate::words::of("Show:")))
            .chain((formats && self.name.is_some()).then(|| crate::words::of("Save as:")))
            .collect();
        let divider = labels.iter().map(|l| f32::from(style::text_width(l.clone(), style::PLAIN_SIZE, font.clone())).ceil()).fold(0.0, f32::max) + m::LABEL_GAP;
        // Narrow panels give up the space beside the name before they
        // shorten the field. Keep the format note aligned with its edge.
        let name_width = (0.7 * width.max(PANEL_SIZE.0 - 2.0 * m::WINDOW_INSET)).min(width);
        if let Some(field) = &self.name {
            let mut control = TextControl::new(cx, field).label("Save as:").width(name_width);
            if formats {
                control = control.divider(divider);
            }
            panel = panel.child(div().w(px(name_width)).child(control));
        }
        if let Some(message) = &self.panel.message {
            panel = panel.child(StringView::new(message.clone()).wrap(true));
        }
        for (i, ch) in self.panel.choices.iter().enumerate() {
            if ch.options.is_empty() {
                panel = panel.child(CheckBox::new(ch.label.clone(), ch.value == "true").id(format!("panel-choice-{i}")).on_toggle(cx.msg_with(move |on: &bool| PanelMsg::Choice(i, on.to_string()))));
            } else {
                let picked = ch.options.iter().position(|(o, _)| *o == ch.value).unwrap_or(0);
                let options: Vec<SharedString> = ch.options.iter().map(|(_, l)| l.clone().into()).collect();
                let ids: Vec<String> = ch.options.iter().map(|(o, _)| o.clone()).collect();
                panel = panel.child(
                    div().w(px(width * 0.7)).child(
                        MenuField::new(format!("panel-choice-{i}"), options, picked)
                            .label(ch.label.clone())
                            .divider(divider)
                            .on_change(cx.msg_with(move |k: &usize| PanelMsg::Choice(i, ids.get(*k).cloned().unwrap_or_default()))),
                    ),
                );
            }
            // The format's note: under its pop-up, from the pop-up's left
            // edge to the name field's right one, a tight step below it.
            if self.panel.format.as_ref().is_some_and(|(f, _)| *f == i)
                && let Some((_, note)) = self.panel.notes.iter().find(|(o, _)| *o == ch.value)
            {
                let quiet = |text: &SharedString| div().child(StringView::new(text.clone()).wrap(true).color(style::secondary_text(&theme::palette())));
                let note = match note {
                    Note::Checking(text) | Note::Keeps(text) => quiet(text),
                    Note::Loses(text) => crate::widgets::inline_warning(text.clone()),
                };
                panel = panel.child(div().w(px(name_width)).pl(px(divider)).mt(px(m::TIGHT - m::SPACING)).child(note));
            }
        }
        let gap = m::SPACING + 2.0;
        let mut row = div().flex().items_center().gap(px(gap)).h(px(m::CONTROL_HEIGHT));
        if let Some((existing, _, _)) = &self.confirm {
            let cancel = Button::new("Cancel").on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(false)));
            let replace = Button::new("Replace").default(true).enabled(!self.checking()).on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(true)));
            let room = width - cancel.natural_width() - replace.natural_width() - 2.0 * gap;
            let name = files::display_basename(existing.file_name().unwrap_or_default());
            let question = |name: &str| olo_kit_base::tr!("“{}” already exists. Replace it?", name);
            let msg = question(&name);
            let ask = div().min_w_0().agent("Alert", msg.clone());
            let font = style::ui_font(FontWeight::BOLD);
            if style::text_width(msg.clone(), style::PLAIN_SIZE, font.clone()) <= px(room) {
                row = row.child(ask.flex_1().child(StringView::new(msg).bold(true).unlabelled()));
            } else {
                // Allow the question its own row. Only the file name
                // may need shortening, and agents keep the full name.
                let (name, _) = style::fit_name_width(&name, style::PLAIN_SIZE, font, width - 2.0 * m::SPACING);
                panel = panel.child(ask.child(StringView::new(question(&name)).bold(true).wrap(true).unlabelled()));
                row = row.justify_end();
            }
            row = row.child(cancel).child(replace);
        } else {
            let mut left = div().flex_1().flex().items_center().gap(px(m::SPACING + 2.0));
            // New Folder, at the row's left end (Save and Folder): dimmed where the folder
            // shown can't take one.
            if self.new_folder_shown() {
                let button = Button::new("New Folder").enabled(self.writable && !self.being_named()).on_click(cx.msg::<ClickEvent>(PanelMsg::NewFolder));
                let button = if self.writable { button } else { button.tip("The folder can’t be written to.") };
                left = left.child(button);
            }
            if show {
                let names: Vec<SharedString> = self.panel.filters.iter().map(|f| f.name.clone().into()).collect();
                let field_w = (width - 2.0 * m::BUTTON_MIN_WIDTH - 4.0 * m::SPACING).min(260.0);
                left = left.child(MenuField::new("panel-filter", names, self.panel.filter).label("Show:").divider(divider).width(field_w).on_change(cx.msg_with(|k: &usize| PanelMsg::Filter(*k))));
            }
            let label = self.panel.action_label.clone().unwrap_or_else(|| {
                match self.panel.mode {
                    Mode::Save => "Save",
                    Mode::Open => "Open",
                    Mode::Folder => "Select",
                }
                .into()
            });
            let single = self.list.state().single().is_some();
            let enabled = match self.panel.mode {
                Mode::Save => !self.checking() && self.name.as_ref().is_some_and(|f| self.valid_save_name(f.read(cx).text())),
                Mode::Open => {
                    if self.panel.pick_folders {
                        !self.list.state().selected.is_empty()
                    } else {
                        single
                    }
                }
                Mode::Folder => !self.loading && self.going_to.is_none() && self.error.is_none(),
            };
            row = row
                .child(left)
                .child(Button::new("Cancel").on_click(cx.msg::<ClickEvent>(PanelMsg::Cancel)))
                .child(Button::new(label).default(true).enabled(enabled).on_click(cx.msg::<ClickEvent>(PanelMsg::Ok)));
        }
        panel = panel.child(row);
        self.keys(panel, cx)
    }
}

impl PanelView {
    /// The panel with its keys: Escape cancels (or puts the question
    /// away), Space looks.
    fn keys(&mut self, panel: Element, cx: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .child(panel)
            // Go to File or Folder: its keys, wherever the keyboard is in
            // the panel; and a path begun in the list, `/` or `~` (not in
            // the middle of a name typed to select it; in Save's field a
            // `/`, which no name has).
            .capture_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                if v.sending_to_go_to && v.go_to.is_some_and(|w| w.take_key(cx, e.clone())) {
                    return;
                }
                if v.card.is_some()
                    && let Some(scroll) = &v.card_scroll
                    && !e.keystroke.modifiers.modified()
                {
                    let page = scroll.bounds().size.height - px(style::line_row(style::PLAIN_SIZE));
                    let y = match e.keystroke.key.as_str() {
                        "pageup" => scroll.offset().y + page,
                        "pagedown" => scroll.offset().y - page,
                        "home" => px(0.0),
                        "end" => -scroll.max_offset().height,
                        _ => return,
                    };
                    scroll.set_offset(cx, point(px(0.0), y));
                    cx.capture_press(e);
                    return;
                }
                if v.confirm.is_some() || v.card.is_some() || v.naming.as_ref().is_some_and(|n| n.field.is_focused(cx)) {
                    return;
                }
                let k = &e.keystroke;
                let in_field = v.name.as_ref().is_some_and(|f| f.is_focused(cx));
                let begun = match k.key.as_str() {
                    _ if crate::keys::pressed(&crate::go_to::shortcut(), k) => Some(""),
                    "/" if !k.modifiers.modified() && (in_field || !v.list.typing()) => Some("/"),
                    "~" if !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform && !in_field && !v.list.typing() => Some("~"),
                    _ => None,
                };
                if let Some(typed) = begun {
                    v.open_go_to(typed, cx);
                    cx.capture_press(e);
                }
            }))
            .on_key_up(cx.listener(|v: &mut Self, e: &olo_interface::KeyUpEvent, cx| {
                if v.sending_to_go_to
                    && let Some(w) = v.go_to
                {
                    w.take_key(cx, e.clone());
                }
            }))
            .on_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| match e.keystroke.key.as_str() {
                // (Escape keeps the new folder's name as it is.)
                "escape" if !e.keystroke.modifiers.modified() && v.naming.is_some() => {
                    v.name_done(false, true, cx);
                    cx.stop_propagation();
                }
                "n" if e.keystroke.modifiers.shift && (e.keystroke.modifiers.platform || e.keystroke.modifiers.control) && !e.keystroke.modifiers.alt && v.new_folder_shown() => {
                    v.new_folder(cx);
                    cx.stop_propagation();
                }
                "escape" if !e.keystroke.modifiers.modified() => {
                    if v.card.is_some() || v.confirm.is_some() {
                        v.replace(false, cx);
                    } else {
                        v.finish(PanelResult::Cancelled, cx);
                    }
                    cx.stop_propagation();
                }
                "space" if !e.keystroke.modifiers.modified() => {
                    // (Not while typing a name, in the list, in Save's field or a new folder's.)
                    let in_field = v.name.as_ref().is_some_and(|f| f.is_focused(cx)) || v.naming.is_some();
                    if !in_field && !v.list.typing() {
                        v.toggle_look(v.selected_file(), cx);
                        cx.stop_propagation();
                    }
                }
                _ => {}
            }))
    }
}

/// Which file a Save panel asks about replacing at `path`: the plain
/// file there, a link there followed.
pub fn replacing(path: &Path) -> Option<files::Identity> {
    match files::entry(path).ok()? {
        files::Entry::At(real) => files::Identity::at(&real).ok().flatten(),
        files::Entry::Dangling => None,
    }
}

fn read(dir: &Path, filters: &[Filter]) -> Result<Vec<Item>, String> {
    use std::os::unix::fs::PermissionsExt;
    let unreadable = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::PermissionDenied => crate::words::tr("You don’t have permission to read that folder.").to_owned(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => crate::words::tr("The folder no longer exists.").to_owned(),
        _ => olo_kit_base::tr!("{} can’t be read.", files::display_basename(dir.file_name().unwrap_or(dir.as_os_str()))),
    };
    let mut items = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let e = entry.map_err(unreadable)?;
        let raw_name = e.file_name();
        if raw_name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = e.path();
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        let is_dir = meta.is_dir();
        let mut fits = 0;
        if !is_dir && !filters.is_empty() {
            let name = raw_name.to_string_lossy();
            // (Its type only when a filter asks by type.)
            let mime = if filters.iter().any(|f| !f.types.is_empty()) { olo_xdg::mime::from_name(&name).unwrap_or_else(|| "application/octet-stream".into()) } else { String::new() };
            for (i, f) in filters.iter().enumerate() {
                if f.matches(&name, &mime) {
                    fits |= 1 << i;
                }
            }
        }
        let name = files::display_basename(&raw_name);
        let (label, otalk) = if meta.is_file() { KindLabel::read(&path) } else { (None, false) };
        items.push(Item {
            difference: Default::default(),
            fits,
            kind: files::kind_for(&path, is_dir, meta.permissions().mode()),
            label,
            otalk,
            raw_name,
            name,
            is_dir,
            size: meta.len(),
            modified: meta.modified().ok(),
        });
    }
    // Compare once on the folder worker, before a header or filter reorders the rows.
    let hints = olo_kit_base::names::differences(items.iter().map(|it| it.name.as_str()));
    for (it, hint) in items.iter_mut().zip(hints) {
        it.difference = hint;
    }
    // What Open With ▸ offers for each kind here, ready for an item's menu.
    let mut kinds: Vec<String> = items.iter().map(|it| olo_xdg::open::kind_of(&it.name, it.is_dir)).collect();
    kinds.sort_unstable();
    kinds.dedup();
    olo_xdg::open::warm(kinds);
    Ok(items)
}

#[cfg(test)]
mod tests;

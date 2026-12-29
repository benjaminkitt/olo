//! The question about several unsaved documents: one alert that lists
//! every one of them with where it goes, and saves them all on Save All.
//!
//! BeOS asked about each window in turn as `QuitRequested` reached it.
//! Olo asks once when one act leaves two or more unsaved documents (Quit,
//! Deskbar's Close All), and keeps [`ask_to_save`](super::ask_to_save)
//! for one. The same window then reports a save that takes time, with
//! Stop, and a save that failed.
//!
//! The window is on a looper of its own and holds no document. It tells
//! the app what to do through a messenger to the app's looper
//! ([`SaveAllEvent`]) and hears how each save went through the
//! [`Report`] it handed out.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use olo_app::Messenger;
use olo_interface::{
    Cx, Element, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, ScrollHandle, SharedString, Styled as _, View, WindowHandle, agent, canvas,
    div, point, px,
};
use olo_kit_base::{files::format_size, metrics as m, places};

use super::{ALERT_ICON, AlertFrame, DEFAULT_RING, Leaving, MESSAGE_RISE, alert_button_width, alert_buttons, changes_lost, message, row_width};
use crate::{
    save_folder::{self, SaveFolder},
    style, theme,
    widgets::{Button, ScrollView, StatusBar, StringView, turning_of},
    words::{count, fill, tr},
};

/// How wide the question is: an alert's, widened for a list of names
/// beside where each goes. Long button labels widen it further.
const WIDTH: f32 = 460.0;
/// How wide a row's name is, beside where it goes.
const NAME: f32 = 196.0;
/// Room for eight single-line rows and the well's frame.
const LIST_HEIGHT: f32 = 8.0 * m::LIST_ROW + 4.0;
/// What stands before a new file's name in its row, in every language.
const ARROW: &str = "→ {}";
/// How long the saves may take before the window says they are under
/// way: saves that end sooner than a person can read "Saving…" close the
/// window with nothing shown in between.
pub const SAVING_SHOWS_AFTER: Duration = Duration::from_millis(400);

/// What the app's unsaved things are called in the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// StyledEdit's.
    Documents,
    /// Viewer's: a picture or a video with edits.
    Files,
    /// Mail's composers, saved as drafts.
    Messages,
}

/// Where a document goes when it is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Goes {
    /// To the file it has. Its row shows that file's folder.
    InPlace(PathBuf),
    /// The same file and folder, with a warning before the save starts.
    InPlaceWarning { path: PathBuf, reason: SharedString },
    /// To a new file in the app's folder for new documents. Its row
    /// shows the file's name after an arrow, and the folder sentence
    /// counts it.
    NewFile(PathBuf),
    /// To a new file beside its own (Viewer's PNG for a HEIC picture,
    /// StyledEdit's Rich Text file). Its row shows the file's name after
    /// an arrow. The folder sentence leaves it out: the app's own
    /// sentence ([`SaveAll::note`]) says why it goes there.
    Beside(PathBuf),
    /// Somewhere that is not a file (Mail's Drafts). Its row shows these
    /// words.
    To(SharedString),
}

impl Goes {
    /// The file it goes to, if it is a file.
    fn path(&self) -> Option<&Path> {
        match self {
            Goes::InPlace(p) | Goes::InPlaceWarning { path: p, .. } | Goes::NewFile(p) | Goes::Beside(p) => Some(p),
            Goes::To(_) => None,
        }
    }

    /// Whether saving it makes a file that wasn't there.
    fn makes_a_file(&self) -> bool {
        matches!(self, Goes::NewFile(_) | Goes::Beside(_))
    }
}

/// A document with unsaved changes, as the question lists it.
#[derive(Debug, Clone)]
pub struct UnsavedDoc {
    /// The app's own id for it: what [`Report::id`] gives back.
    pub id: u64,
    /// Its name as its tab shows it.
    pub name: SharedString,
    pub goes: Goes,
    /// How many bytes its file will be, where the app knows: with every
    /// document's known, the bar says how much is written.
    pub bytes: Option<u64>,
}

/// What to ask ([`ask_to_save_all`]).
#[derive(Debug, Clone)]
pub struct SaveAll {
    /// The app's name: the alert's title, and the failure report's.
    pub app: &'static str,
    /// [`Leaving::Closing`] or [`Leaving::Quitting`].
    pub leaving: Leaving,
    pub kind: Kind,
    /// Two or more, in the order of their tabs.
    pub docs: Vec<UnsavedDoc>,
    /// Where new documents go ([`save_folder::resolve`]): the folder
    /// sentence names it, and the folder the person chose where it could
    /// not be found.
    pub folder: Option<SaveFolder>,
    /// A sentence of the app's own, said after the folder sentence and
    /// before the one about losing changes: why some go beside their
    /// files (Viewer: "Viewer can’t write HEIC, so that picture is saved
    /// beside the original as the PNG shown.").
    pub note: Option<SharedString>,
}

/// What the question tells the app, through the messenger it was given:
/// on the app's looper. The work a save asks for is done on a worker.
pub enum SaveAllEvent {
    /// Save this document now, and answer through the report. Asked for
    /// one document at a time, in the list's order.
    Save(Report),
    /// The question is over.
    Done(SaveAllAnswer),
    /// Its window has gone: after `Done`, once a failure report has been
    /// read (its OK, Escape or its close box), or without a `Done` when
    /// the window couldn't be opened. An app that answers one question at
    /// a time waits for this before it asks another.
    Closed,
}

/// How the question ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveAllAnswer {
    /// Cancel, Escape or its close box: nothing changes.
    Cancelled,
    /// Close them all without saving, once the app has checked that no
    /// window changed while it asked.
    DontSave,
    /// Every row was saved or left for the next question: the app counts
    /// its unsaved windows again before it closes any.
    Saved { new_files: Vec<PathBuf> },
    /// At least one could not be saved, Stop pressed or not: close
    /// nothing. The window stays to say which and why.
    Failed { new_files: Vec<PathBuf> },
    /// Stopped by the person with nothing failed: close nothing. What was
    /// saved stays saved.
    Stopped { new_files: Vec<PathBuf> },
}

impl SaveAllAnswer {
    /// The files that weren't there before the run, by the paths they
    /// were written under: what the app's notification names.
    pub fn new_files(&self) -> &[PathBuf] {
        match self {
            SaveAllAnswer::Saved { new_files } | SaveAllAnswer::Failed { new_files } | SaveAllAnswer::Stopped { new_files } => new_files,
            SaveAllAnswer::Cancelled | SaveAllAnswer::DontSave => &[],
        }
    }
}

/// Why a save failed that no `io::Error` says, worded by the kit so every
/// app says the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The file at the document's name is not the one its window read:
    /// nothing was written over it.
    ChangedOutside,
    /// The folder's file system can make a new file only by writing over
    /// whatever is at its name, so none was made.
    NoSafeNewFile,
}

/// How one document's save goes: given with [`SaveAllEvent::Save`],
/// moved to the thread that writes it. It ends with one of
/// [`Report::saved`], [`Report::failed`], [`Report::failed_because`],
/// [`Report::failed_as`] or [`Report::left`]; dropped without one, it
/// says [`Report::left`].
pub struct Report {
    id: u64,
    /// What a failure's words name.
    words: FailureWords,
    to: Messenger<SaveAllMessage>,
    stop: Arc<StopFlag>,
    ended: bool,
}

impl Report {
    /// The document to save ([`UnsavedDoc::id`]).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether the person pressed Stop. The writer asks between the
    /// pieces it writes and once more just before it puts the file under
    /// its name, and never after that has begun: stopped there, it
    /// removes what it wrote and answers [`Report::left`].
    pub fn stopped(&self) -> bool {
        self.stop.is_set()
    }

    /// What [`Report::stopped`] says, for a writer that runs on a worker
    /// of its own while the report stays with the document's window.
    pub fn stop_check(&self) -> StopCheck {
        StopCheck(self.stop.clone())
    }

    /// `bytes` of this document's file are written so far.
    pub fn wrote(&self, bytes: u64) {
        self.to.send(SaveAllMessage::Wrote(self.id, bytes));
    }

    /// How far this document's save is, from 0 to 1, where its size isn't
    /// known beforehand (a video being exported): the bar counts it as
    /// that much of a row.
    pub fn progress(&self, done: f32) {
        self.to.send(SaveAllMessage::Progress(self.id, done.clamp(0.0, 1.0)));
    }

    /// How its failure is worded, for a writer that words it on a worker
    /// of its own ([`FailureWords::io`]).
    pub fn words(&self) -> FailureWords {
        self.words.clone()
    }

    /// Saved, at `at`: a new file's name as it came to be.
    pub fn saved(self, at: PathBuf) {
        let id = self.id;
        self.end(SaveAllMessage::Saved(id, at));
    }

    /// Not saved: `error` is what the system said, and `at` what it said
    /// it of (the file itself, or the folder a new file couldn't be made
    /// in). The question says why in the person's words, worded here.
    /// Call it from the writer's thread: the words name the usual folders
    /// as Tracker does, and a network's disk that stopped answering by
    /// the mount it came from, both read from the system.
    pub fn failed(self, at: &Path, error: &io::Error) {
        let words = self.reason(at, error);
        self.failed_as(words);
    }

    /// Not saved, for one of the reasons no `io::Error` says. Worded
    /// here, as [`Report::failed`] is: call it from the writer's thread.
    pub fn failed_because(self, reason: Reason) {
        let words = self.reason_because(reason);
        self.failed_as(words);
    }

    /// The line [`Report::failed`] would put under the row, without
    /// ending the report: for an app whose writer words the failure on
    /// its own thread and gives the report back to the document's window,
    /// which takes the outcome first and then ends it with
    /// [`Report::failed_as`]. Reads the disk as `failed` does.
    pub fn reason(&self, at: &Path, error: &io::Error) -> String {
        self.words.io(at, error)
    }

    /// The line [`Report::failed_because`] would put under the row,
    /// without ending the report ([`Report::reason`]).
    pub fn reason_because(&self, reason: Reason) -> String {
        self.words.because(reason)
    }

    /// Not saved, for a reason only the app has: `reason` is the whole
    /// line under the row, from its catalog (StyledEdit's picture that
    /// can't be read). A fault the system reports goes through
    /// [`Report::failed`], so every app says the same thing for it.
    pub fn failed_as(self, reason: impl Into<String>) {
        let id = self.id;
        self.end(SaveAllMessage::FailedAs(id, reason.into()));
    }

    /// Not saved, and not failed: the document goes elsewhere now than
    /// its row says, or has nothing unsaved any more, so it is left for
    /// the next question; or Stop was pressed before its file was put
    /// under its name, and the file is as it was.
    pub fn left(self) {
        let id = self.id;
        self.end(SaveAllMessage::Left(id));
    }

    fn end(mut self, said: SaveAllMessage) {
        self.ended = true;
        self.to.send(said);
    }
}

/// Whether Stop was pressed ([`Report::stop_check`]): a writer's own copy.
#[derive(Debug, Clone)]
pub struct StopCheck(Arc<StopFlag>);

impl StopCheck {
    pub fn stopped(&self) -> bool {
        self.0.is_set()
    }

    /// `cancel` set when Stop is pressed, or now if it has been: for work
    /// that watches a flag of its own (a video's export), so Stop reaches
    /// it at once wherever it is.
    pub fn also_cancels(&self, cancel: Arc<AtomicBool>) {
        let mut also = self.0.also.lock().unwrap_or_else(|e| e.into_inner());
        if self.0.is_set() {
            cancel.store(true, Ordering::Release);
        } else {
            also.push(cancel);
        }
    }
}

/// The question's Stop: pressed or not, and the flags it sets as well
/// ([`StopCheck::also_cancels`]).
#[derive(Debug, Default)]
struct StopFlag {
    stopped: AtomicBool,
    also: std::sync::Mutex<Vec<Arc<AtomicBool>>>,
}

impl StopFlag {
    fn is_set(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn set(&self) {
        let also = self.also.lock().unwrap_or_else(|e| e.into_inner());
        self.stopped.store(true, Ordering::Release);
        for cancel in also.iter() {
            cancel.store(true, Ordering::Release);
        }
    }
}

/// How a row's failure is worded ([`Report::words`]), the same on any
/// thread.
#[derive(Debug, Clone)]
pub struct FailureWords {
    /// The file its row says it goes to. None for one that isn't a file
    /// (Mail's draft).
    goes: Option<PathBuf>,
    /// The row's name: what the words of one that isn't a file name.
    name: SharedString,
}

impl FailureWords {
    /// The same explanation for a save outside Save All. `to` is the
    /// destination, `at` the file or folder the operation failed on.
    /// Call this on a worker. It can read folder names and mount information.
    pub fn file_error(to: &Path, at: &Path, error: &io::Error) -> String {
        Fault::of(at, error).said(to, at)
    }

    /// The line under the row when the system said `error` of `at` (the
    /// file itself, or the folder a new file couldn't be made in). Reads
    /// the usual folders' names and the system's table of mounts: call it
    /// from a worker.
    pub fn io(&self, at: &Path, error: &io::Error) -> String {
        match &self.goes {
            Some(goes) => Self::file_error(goes, at, error),
            None => self.of_message(error),
        }
    }

    /// The line under the row for one of the reasons no `io::Error` says.
    pub fn because(&self, reason: Reason) -> String {
        let fault = match reason {
            Reason::ChangedOutside => Fault::Changed,
            Reason::NoSafeNewFile => Fault::NoSafeNewFile,
        };
        match &self.goes {
            Some(goes) => fault.said(goes, goes),
            None if fault == Fault::Changed => crate::tr!("“{}” changed outside this window.", self.name),
            None => self.of_message(&io::ErrorKind::Unsupported.into()),
        }
    }

    /// A row that isn't a file names itself where a file's name would
    /// go, and never the app's own files that hold it.
    fn of_message(&self, error: &io::Error) -> String {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => crate::tr!("There isn’t enough room on the disk for “{}”.", self.name),
            io::ErrorKind::PermissionDenied => crate::tr!("You don’t have permission to change “{}”.", self.name),
            io::ErrorKind::ReadOnlyFilesystem => crate::tr!("“{}” is on a read-only disk.", self.name),
            _ => crate::tr!("It couldn’t be written ({}).", crate::files::system_reason(&error.to_string())),
        }
    }
}

impl Drop for Report {
    /// (A writer that ends without a word, a worker that panicked, leaves
    /// the document as it was: the run goes on, and the app's count
    /// afterwards finds it unsaved.)
    fn drop(&mut self) {
        if !self.ended {
            self.to.send(SaveAllMessage::Left(self.id));
        }
    }
}

/// Why a save failed, as far as the question tells one reason from
/// another.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fault {
    /// The file is not the one its window read ([`Reason::ChangedOutside`]).
    Changed,
    /// No new file can be made safely ([`Reason::NoSafeNewFile`]).
    NoSafeNewFile,
    NoRoom,
    NotAllowed,
    ReadOnly,
    NoFolder,
    /// The folder is on a network's disk that isn't answering: the name
    /// that disk is mounted under.
    NotConnected(String),
    /// Anything else, in the system's words.
    Other(String),
}

impl Fault {
    fn of(at: &Path, error: &io::Error) -> Fault {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Fault::NoRoom,
            io::ErrorKind::PermissionDenied => Fault::NotAllowed,
            io::ErrorKind::ReadOnlyFilesystem => Fault::ReadOnly,
            io::ErrorKind::NotFound => Fault::NoFolder,
            _ if gone_away(error) => network_disk(at).map_or_else(|| Fault::Other(error.to_string()), Fault::NotConnected),
            _ => Fault::Other(error.to_string()),
        }
    }

    /// The line under a failed row. `to` is where the document was going
    /// and `at` what the system's error was about. Reads the usual
    /// folders' names from the disk.
    fn said(&self, to: &Path, at: &Path) -> String {
        let usual = save_folder::Usual::read();
        let name = |p: &Path| usual.name(p);
        let folder_of = |p: &Path| name(p.parent().unwrap_or(p));
        let folder = |p: &Path| if p == to { folder_of(p) } else { name(p) };
        match self {
            Fault::Changed => crate::tr!("“{}” changed outside this window.", name(to)),
            Fault::NoSafeNewFile => crate::tr!("New files can’t be saved in “{}” without the risk of replacing another file.", folder_of(to)),
            Fault::NoRoom => crate::tr!("There isn’t enough room on the disk for “{}”.", name(to)),
            Fault::NotAllowed if at == to => crate::tr!("You don’t have permission to change “{}”.", name(to)),
            Fault::NotAllowed => crate::tr!("You don’t have permission to save in “{}”.", name(at)),
            Fault::ReadOnly => crate::tr!("“{}” is on a read-only disk.", name(at)),
            Fault::NoFolder => crate::tr!("The folder “{}” can’t be found.", folder(at)),
            Fault::NotConnected(disk) => crate::tr!("“{0}” is on “{1}”, which isn’t connected.", folder(at), disk),
            Fault::Other(words) => crate::tr!("It couldn’t be written ({}).", crate::files::system_reason(words)),
        }
    }
}

/// Whether `error` is a network's that stopped answering (a share whose
/// host went away, a FUSE mount whose program ended).
fn gone_away(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOTCONN | libc::EHOSTDOWN | libc::EHOSTUNREACH | libc::ENETDOWN | libc::ENETUNREACH | libc::ECONNABORTED | libc::ECONNRESET | libc::ECONNREFUSED | libc::ETIMEDOUT | libc::ESTALE)
    )
}

/// The name of the network's disk `at` is on: the folder its mount is
/// at, as Tracker names it ("Shared" for `/mnt/Shared`). Reads the
/// system's table of mounts.
fn network_disk(at: &Path) -> Option<String> {
    let mounts = olo_files::mounts::Mounts::read(Path::new(olo_files::mounts::MOUNTINFO)).ok()?;
    mounts.points().iter().filter(|point| at.starts_with(point) && point.parent().is_some()).max_by_key(|point| point.components().count()).map(|point| label(point))
}

/// What the question's window is told.
#[derive(Clone)]
pub enum SaveAllMessage {
    Choose(Choice),
    /// The saves have taken [`SAVING_SHOWS_AFTER`]: say they are under way.
    ShowSaving,
    Wrote(u64, u64),
    /// How far a save of unknown size is, from 0 to 1.
    Progress(u64, f32),
    Saved(u64, PathBuf),
    /// Not saved, and why, worded on the writer's thread.
    FailedAs(u64, String),
    Left(u64),
    /// The act can't go on (work it waited for failed): the question
    /// ends as its Cancel ends it, a run as Stop ends it, and a failure
    /// report stays to be read.
    Halt,
}

/// A button of the question's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Cancel,
    DontSave,
    SaveAll,
    Stop,
    Ok,
}

/// What became of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fate {
    /// Not tried yet.
    Waiting,
    Saving,
    Saved(PathBuf),
    Failed(String),
    /// Passed over, as it was: left for the next question, or stopped
    /// before its file was put in place.
    Left,
}

struct Row {
    doc: UnsavedDoc,
    fate: Fate,
    wrote: u64,
    /// How far its save is, where its size isn't known.
    done: f32,
}

impl Row {
    /// Ended, one way or another: what the bar counts as passed.
    fn ended(&self) -> bool {
        !matches!(self.fate, Fate::Waiting | Fate::Saving)
    }

    /// In the failure report: what was tried and came to something.
    fn reported(&self) -> bool {
        matches!(self.fate, Fate::Saved(_) | Fate::Failed(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Asking,
    /// Saving; `true` once the window says so.
    Saving(bool),
    /// The failure report.
    Failed,
}

/// The question's window ([`ask_to_save_all`]).
pub struct SaveAllQuestion {
    app: &'static str,
    leaving: Leaving,
    kind: Kind,
    /// The question and its explanation, as asked.
    asked: (String, String),
    /// Where each row goes, as its second column says while it asks.
    goes: Vec<String>,
    rows: Vec<Row>,
    /// The app, on its looper.
    tells: Tells,
    /// How long the saves may take before it says so: [`SAVING_SHOWS_AFTER`].
    shows_after: Duration,
    stage: Stage,
    /// The row being saved.
    current: usize,
    stop: Arc<StopFlag>,
    timer: Option<olo_app::TimerId>,
    /// Answered: later clicks and keys do nothing.
    done: bool,
    focus: FocusHandle,
    scroll: ScrollHandle,
}

/// Asks once about every document in `ask.docs` (two or more): Cancel,
/// Don’t Save, Save All (the default). `app` hears what to save and how
/// it ended: a messenger to the app's own message handler
/// (`crate::app_messenger(app.looper().handle(), …)`), which outlives
/// every window the question is about.
///
/// On Save All the question asks for each document in turn
/// ([`SaveAllEvent::Save`]) and waits for its [`Report`]. Saves that all
/// end within [`SAVING_SHOWS_AFTER`] close it with nothing more shown;
/// slower ones turn it into a progress report with Stop. A failure never
/// stops the rest. If any failed it stays open as a failure report with
/// OK, after `Done(Failed)`. [`SaveAllEvent::Closed`] says when its window
/// has gone, the report read or the window never opened.
///
/// Wording it looks up the usual folders' names, which reads the disk:
/// call it from the worker that settled the documents' new names, never
/// from a looper. Its handle brings it forward when the act is asked for
/// again ([`crate::raise`]).
pub fn ask_to_save_all(ask: SaveAll, app: Messenger<SaveAllEvent>) -> WindowHandle<SaveAllQuestion> {
    WordedSaveAll::new(ask).open(app)
}

/// [`ask_to_save_all`] in two steps, for an app that holds something for
/// the question only once it is about to open (Viewer holds itself
/// running): [`WordedSaveAll::new`] words it, reading the disk, and
/// [`WordedSaveAll::open`] opens it, reading nothing.
pub struct WordedSaveAll(Asked);

impl WordedSaveAll {
    /// Words and measures the question. Reads the usual folders' names,
    /// which may wait on a disk that is slow to answer: on the worker
    /// that settled the documents' new names, never on a looper.
    pub fn new(ask: SaveAll) -> WordedSaveAll {
        WordedSaveAll(Asked::new(ask))
    }

    /// Opens it, from any thread, as [`ask_to_save_all`] does.
    pub fn open(self, app: Messenger<SaveAllEvent>) -> WindowHandle<SaveAllQuestion> {
        self.0.open(app)
    }
}

/// Ends `question` as the act can't go on: cancelled while it asks,
/// stopped after the save under way while it saves
/// ([`SaveAllMessage::Halt`]). Its answer comes as usual.
pub fn halt_save_all(question: &WindowHandle<SaveAllQuestion>) {
    question.update(|q, cx| q.message(SaveAllMessage::Halt, cx));
}

/// A question worded and measured, ready for its window.
#[derive(Clone)]
pub(crate) struct Asked {
    app: &'static str,
    leaving: Leaving,
    kind: Kind,
    words: (String, String),
    goes: Vec<String>,
    docs: Vec<UnsavedDoc>,
    width: f32,
    /// [`SAVING_SHOWS_AFTER`], but for a test's held save.
    shows_after: Duration,
}

impl Asked {
    /// Words and measures it. Reads the usual folders' names. Each name
    /// is drawn on one line ([`style::one_line`]); the paths the app
    /// writes stay as they are.
    pub(crate) fn new(mut ask: SaveAll) -> Asked {
        for doc in &mut ask.docs {
            if let std::borrow::Cow::Owned(name) = style::one_line(&doc.name) {
                doc.name = name.into();
            }
        }
        let buttons = [tr("Cancel"), tr("Don’t Save"), tr("Save All")];
        let each = alert_button_width(&buttons);
        let width = row_width(buttons.iter().map(|_| each)).max(WIDTH);
        // Mail's drafts and copies beside the original show no folder.
        let usual = if ask.docs.iter().any(|d| matches!(d.goes, Goes::NewFile(_) | Goes::InPlace(_) | Goes::InPlaceWarning { .. })) { save_folder::Usual::read() } else { save_folder::Usual::default() };
        let words = asking_words(&ask, &usual);
        let goes = ask
            .docs
            .iter()
            .map(|doc| match &doc.goes {
                Goes::InPlace(path) | Goes::InPlaceWarning { path, .. } => usual.name(path.parent().unwrap_or(path)),
                Goes::NewFile(path) | Goes::Beside(path) => fill(ARROW, &[&label(path)]),
                Goes::To(words) => style::one_line(words).into_owned(),
            })
            .collect();
        Asked { app: ask.app, leaving: ask.leaving, kind: ask.kind, words, goes, docs: ask.docs, width, shows_after: SAVING_SHOWS_AFTER }
    }

    /// Opens the question (see [`ask_to_save_all`]), from any thread.
    pub(crate) fn open(self, app: Messenger<SaveAllEvent>) -> WindowHandle<SaveAllQuestion> {
        // (A window that couldn't be opened never builds its view: the
        // app hears it has gone all the same, as `Tells` drops.)
        let tells = Tells { app, closed: false };
        crate::open_window(self.options(), move |cx| {
            cx.activate_window();
            self.view(tells, cx)
        })
    }

    /// Its window: an alert, as tall as each of its states needs
    /// (`WindowOptions::fits_content`), from the least an alert with its
    /// icon is.
    pub(crate) fn options(&self) -> crate::WindowOptions {
        let least = m::WINDOW_INSET + ALERT_ICON + m::WINDOW_INSET + m::CONTROL_HEIGHT + DEFAULT_RING + m::WINDOW_INSET;
        crate::WindowOptions::alert(self.app, self.width, least)
    }

    /// Its view, in its window.
    pub(crate) fn view(self, tells: Tells, cx: &mut Cx<SaveAllQuestion>) -> SaveAllQuestion {
        let focus = FocusHandle::new();
        focus.focus(cx);
        SaveAllQuestion {
            app: self.app,
            leaving: self.leaving,
            kind: self.kind,
            asked: self.words,
            goes: self.goes,
            rows: self.docs.into_iter().map(|doc| Row { doc, fate: Fate::Waiting, wrote: 0, done: 0.0 }).collect(),
            tells,
            shows_after: self.shows_after,
            stage: Stage::Asking,
            current: 0,
            stop: Arc::new(StopFlag::default()),
            timer: None,
            done: false,
            focus,
            scroll: ScrollHandle::new(),
        }
    }
}

/// The app's messenger, which tells it [`SaveAllEvent::Closed`] once: as
/// the question's window closes, or as this is dropped before that (the
/// window never opened, or its looper ended without closing it). Each
/// goes after everything else the question told the app.
pub(crate) struct Tells {
    app: Messenger<SaveAllEvent>,
    closed: bool,
}

impl Tells {
    fn send(&self, event: SaveAllEvent) {
        self.app.send(event);
    }

    fn closed(&mut self) {
        if !std::mem::replace(&mut self.closed, true) {
            self.app.send(SaveAllEvent::Closed);
        }
    }
}

impl Drop for Tells {
    fn drop(&mut self) {
        self.closed();
    }
}

/// The question about `n` of `kind`, before `leaving`. (One act closes
/// several: Quit, Deskbar's Close All, or the session's end. Reverting
/// and moving on are one document's, and ask as closing does.)
fn question(kind: Kind, leaving: Leaving, n: u64) -> String {
    match (kind, leaving) {
        (Kind::Documents, Leaving::Quitting) => count(n, "Save changes to 1 document before quitting?", "Save changes to {n} documents before quitting?"),
        (Kind::Documents, Leaving::LoggingOut) => count(n, "Save changes to 1 document before logging out?", "Save changes to {n} documents before logging out?"),
        (Kind::Documents, Leaving::Restarting) => count(n, "Save changes to 1 document before restarting?", "Save changes to {n} documents before restarting?"),
        (Kind::Documents, Leaving::ShuttingDown) => count(n, "Save changes to 1 document before shutting down?", "Save changes to {n} documents before shutting down?"),
        (Kind::Documents, _) => count(n, "Save changes to 1 document before closing?", "Save changes to {n} documents before closing?"),
        (Kind::Files, Leaving::Quitting) => count(n, "Save changes to 1 file before quitting?", "Save changes to {n} files before quitting?"),
        (Kind::Files, Leaving::LoggingOut) => count(n, "Save changes to 1 file before logging out?", "Save changes to {n} files before logging out?"),
        (Kind::Files, Leaving::Restarting) => count(n, "Save changes to 1 file before restarting?", "Save changes to {n} files before restarting?"),
        (Kind::Files, Leaving::ShuttingDown) => count(n, "Save changes to 1 file before shutting down?", "Save changes to {n} files before shutting down?"),
        (Kind::Files, _) => count(n, "Save changes to 1 file before closing?", "Save changes to {n} files before closing?"),
        (Kind::Messages, Leaving::Quitting) => count(n, "Save 1 message as a draft before quitting?", "Save {n} messages as drafts before quitting?"),
        (Kind::Messages, Leaving::LoggingOut) => count(n, "Save 1 message as a draft before logging out?", "Save {n} messages as drafts before logging out?"),
        (Kind::Messages, Leaving::Restarting) => count(n, "Save 1 message as a draft before restarting?", "Save {n} messages as drafts before restarting?"),
        (Kind::Messages, Leaving::ShuttingDown) => count(n, "Save 1 message as a draft before shutting down?", "Save {n} messages as drafts before shutting down?"),
        (Kind::Messages, _) => count(n, "Save 1 message as a draft before closing?", "Save {n} messages as drafts before closing?"),
    }
}

/// What a question says of what isn't saved.
fn lost(kind: Kind) -> &'static str {
    match kind {
        Kind::Messages => tr("Messages you don’t save will be lost."),
        Kind::Documents | Kind::Files => changes_lost(),
    }
}

/// The question and what it means, as the documents are: the folder
/// sentence, the app's own, then what is lost without saving.
fn asking_words(ask: &SaveAll, usual: &save_folder::Usual) -> (String, String) {
    let question = question(ask.kind, ask.leaving, ask.docs.len() as u64);
    let new: Vec<&Path> = ask.docs.iter().filter_map(|d| matches!(d.goes, Goes::NewFile(_)).then(|| d.goes.path()).flatten()).collect();
    let dir = ask.folder.as_ref().map(|f| f.dir.clone()).or_else(|| new.first().and_then(|p| p.parent()).map(Path::to_owned));
    let folder = dir.as_deref().map(|d| usual.name(d)).unwrap_or_default();
    let missing = ask.folder.as_ref().and_then(|f| f.missing.as_deref());
    let goes = match (missing, new.len() as u64) {
        (_, 0) => None,
        (Some(missing), n) => Some(fill(
            &count(
                n,
                "“{0}” can’t be found, so the one that was never saved goes to {1} under the name shown.",
                "“{0}” can’t be found, so the {n} that were never saved go to {1} under the names shown.",
            ),
            &[&usual.name(missing), &folder],
        )),
        (None, n) => Some(fill(&count(n, "The one that was never saved goes to {} under the name shown.", "The {n} that were never saved go to {} under the names shown."), &[&folder])),
    };
    let said: Vec<String> = goes.into_iter().chain(ask.note.as_ref().map(|n| n.to_string())).chain([lost(ask.kind).to_owned()]).collect();
    (question, said.join(" "))
}

/// The first line while the saves are shown: saving `n` of `kind`.
fn saving_words(kind: Kind, n: u64) -> String {
    match kind {
        Kind::Documents => count(n, "Saving 1 document…", "Saving {n} documents…"),
        Kind::Files => count(n, "Saving 1 file…", "Saving {n} files…"),
        Kind::Messages => count(n, "Saving 1 message as a draft…", "Saving {n} messages as drafts…"),
    }
}

/// The failure report's first line: `n` of `kind` failed.
fn failed_words(kind: Kind, n: u64) -> String {
    match kind {
        Kind::Documents => count(n, "1 document couldn’t be saved.", "{n} documents couldn’t be saved."),
        Kind::Files => count(n, "1 file couldn’t be saved.", "{n} files couldn’t be saved."),
        Kind::Messages => count(n, "1 message couldn’t be saved as a draft.", "{n} messages couldn’t be saved as drafts."),
    }
}

/// The failure report's last sentence: the other `n` were saved.
fn others_words(kind: Kind, n: u64) -> String {
    match kind {
        Kind::Documents => count(n, "The other document was saved.", "The other {n} documents were saved."),
        Kind::Files => count(n, "The other file was saved.", "The other {n} files were saved."),
        Kind::Messages => count(n, "The other message was saved as a draft.", "The other {n} messages were saved as drafts."),
    }
}

/// The failure report's first sentence: what is still as it was.
fn still_open(leaving: Leaving, app: &str) -> String {
    match leaving {
        Leaving::LoggingOut => crate::words::tr("You’re still logged in, and nothing was closed.").to_owned(),
        Leaving::Restarting => crate::words::tr("The computer didn’t restart, and nothing was closed.").to_owned(),
        Leaving::ShuttingDown => crate::words::tr("The computer didn’t shut down, and nothing was closed.").to_owned(),
        Leaving::Closing | Leaving::Quitting | Leaving::Reverting | Leaving::MovingOn => crate::tr!("{} is still open, and nothing was closed.", app),
    }
}

impl SaveAllQuestion {
    fn tell(&self, event: SaveAllEvent) {
        self.tells.send(event);
    }

    /// Ends the question with `answer`, closing its window.
    fn end(&mut self, answer: SaveAllAnswer, cx: &mut Cx<Self>) {
        if std::mem::replace(&mut self.done, true) {
            return;
        }
        self.drop_timer(cx);
        cx.close_window();
        self.tell(SaveAllEvent::Done(answer));
    }

    fn drop_timer(&mut self, cx: &mut Cx<Self>) {
        if let Some(timer) = self.timer.take() {
            cx.cancel(timer);
        }
    }

    fn choose(&mut self, choice: Choice, cx: &mut Cx<Self>) {
        match (self.stage, choice) {
            (Stage::Asking, Choice::Cancel) => self.end(SaveAllAnswer::Cancelled, cx),
            (Stage::Asking, Choice::DontSave) => self.end(SaveAllAnswer::DontSave, cx),
            (Stage::Asking, Choice::SaveAll) => {
                self.stage = Stage::Saving(false);
                self.timer = Some(cx.after_do(self.shows_after, |q: &mut Self, cx| {
                    q.timer = None;
                    q.message(SaveAllMessage::ShowSaving, cx);
                }));
                self.save_current(cx);
            }
            // (The save under way answers, and the run ends there.)
            (Stage::Saving(_), Choice::Stop) => {
                self.stop.set();
                cx.invalidate();
            }
            (Stage::Failed, Choice::Ok) => cx.close_window(),
            _ => {}
        }
    }

    /// Asks the app to save the current row.
    fn save_current(&mut self, cx: &mut Cx<Self>) {
        let row = &mut self.rows[self.current];
        row.fate = Fate::Saving;
        let words = FailureWords { goes: row.doc.goes.path().map(Path::to_owned), name: row.doc.name.clone() };
        let report = Report { id: row.doc.id, words, to: cx.messenger(), stop: self.stop.clone(), ended: false };
        cx.invalidate();
        self.tell(SaveAllEvent::Save(report));
    }

    /// The new files the run made, as they were written.
    fn new_files(&self) -> Vec<PathBuf> {
        self.rows
            .iter()
            .filter_map(|r| match &r.fate {
                Fate::Saved(at) if r.doc.goes.makes_a_file() => Some(at.clone()),
                _ => None,
            })
            .collect()
    }

    /// The current row is answered: the next one, or the end of the run.
    fn next(&mut self, cx: &mut Cx<Self>) {
        let stopped = self.stop.is_set();
        if !stopped && self.current + 1 < self.rows.len() {
            self.current += 1;
            return self.save_current(cx);
        }
        let new_files = self.new_files();
        if self.rows.iter().any(|r| matches!(r.fate, Fate::Failed(_))) {
            // (Its report, whether or not Stop was pressed meanwhile: a
            // reason is never dropped.)
            self.drop_timer(cx);
            self.stage = Stage::Failed;
            self.done = true;
            // (From its top, where what failed is listed: wherever the
            // person had scrolled the run to.)
            self.scroll.set_offset(cx, point(px(0.0), px(0.0)));
            self.focus.focus(cx);
            cx.invalidate();
            self.tell(SaveAllEvent::Done(SaveAllAnswer::Failed { new_files }));
        } else if stopped {
            // (Stop, even where the last save had gone through by then:
            // the person asked for the act to go no further.)
            self.end(SaveAllAnswer::Stopped { new_files }, cx);
        } else {
            self.end(SaveAllAnswer::Saved { new_files }, cx);
        }
    }

    /// The row a report is about, if it is the one being saved: a late
    /// word about another is no news.
    fn saving(&mut self, id: u64) -> Option<&mut Row> {
        let row = self.rows.get_mut(self.current)?;
        (matches!(self.stage, Stage::Saving(_)) && row.doc.id == id && row.fate == Fate::Saving).then_some(row)
    }

    /// One document's row, `goes` where it goes as asked.
    fn row(&self, row: &Row, goes: &str) -> Element {
        let p = theme::palette();
        let name = row.doc.name.clone();
        let dim = style::secondary_text(&p);
        let two = |beside: Element, value: String| {
            div()
                .relative()
                .w_full()
                .h(px(m::LIST_ROW))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().w(px(NAME)).flex_shrink_0().min_w_0().child(StringView::new(name.clone()).height(m::LIST_ROW).name(true).color(style::c(p.list_item_text)).unlabelled()))
                .child(div().flex_1().min_w_0().child(beside))
                .child(told(name.clone(), value.into()))
                .into_element()
        };
        let quiet = |text: String| StringView::new(text).height(m::LIST_ROW).cut(true).dim(true).unlabelled().into_element();
        let failure = style::c(olo_theme::readable(p.failure, p.list_background, 4.5));
        match (self.stage, &row.fate) {
            (Stage::Asking | Stage::Saving(false), _) => match &row.doc.goes {
                Goes::InPlaceWarning { reason, .. } => {
                    let warning = style::one_line(reason).into_owned();
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(two(quiet(goes.to_owned()), format!("{goes}\n{warning}")))
                        .child(div().w_full().pb(px(m::TIGHT - 2.0)).child(StringView::new(warning).wrap(true).color(failure).unlabelled()))
                        .into_element()
                }
                Goes::NewFile(path) | Goes::Beside(path) => two(with_name(ARROW, &label(path), dim), goes.to_owned()),
                Goes::InPlace(_) | Goes::To(_) => two(quiet(goes.to_owned()), goes.to_owned()),
            },
            (Stage::Saving(true), Fate::Waiting | Fate::Left) => two(quiet(String::new()), String::new()),
            (Stage::Saving(true), Fate::Saving) => {
                let said = tr("Saving…");
                let mark = div().flex().flex_row().items_center().gap(px(m::MARK_GAP)).child(turning_of(10.0)).child(StringView::new(said).height(m::LIST_ROW).unlabelled()).into_element();
                two(mark, said.to_owned())
            }
            (Stage::Saving(true), Fate::Saved(_)) => two(quiet(tr("Saved").to_owned()), tr("Saved").to_owned()),
            // (Its reason waits for the report: wrapped here, it would
            // make the window grow while the person watches the run.)
            (Stage::Saving(true), Fate::Failed(_)) => {
                let said = tr("Not saved");
                two(StringView::new(said).height(m::LIST_ROW).cut(true).color(failure).unlabelled().into_element(), said.to_owned())
            }
            (Stage::Failed, Fate::Saved(at)) if row.doc.goes.makes_a_file() => {
                let file = label(at);
                two(with_name(tr("Saved as {}"), &file, dim), crate::tr!("Saved as {}", file))
            }
            (Stage::Failed, Fate::Saved(_)) => two(quiet(tr("Saved").to_owned()), tr("Saved").to_owned()),
            (Stage::Failed, Fate::Failed(why)) => div()
                .relative()
                .w_full()
                .flex()
                .flex_col()
                .child(div().w_full().h(px(m::LIST_ROW)).child(with_name(tr("{} · Not saved"), &name, failure)))
                .child(div().w_full().pb(px(m::TIGHT - 2.0)).child(StringView::new(why.clone()).wrap(true).dim(true).unlabelled()))
                .child(told(name.clone(), crate::tr!("{}: {}", tr("Not saved"), why).into()))
                .into_element(),
            // (Not tried, or left as it was: the report leaves it out.)
            (Stage::Failed, _) => div().into_element(),
        }
    }

    /// The rows in the order shown, each with where it goes as asked: as
    /// listed, but for a failure's report, which leads with what failed
    /// and leaves out what wasn't tried.
    fn shown(&self) -> Vec<(&Row, &str)> {
        let mut rows: Vec<(&Row, &str)> = self.rows.iter().zip(self.goes.iter().map(String::as_str)).collect();
        if self.stage == Stage::Failed {
            rows.retain(|(r, _)| r.reported());
            rows.sort_by_key(|(r, _)| !matches!(r.fate, Fate::Failed(_)));
        }
        rows
    }

    /// The first line and what is under it.
    fn words(&self) -> (String, String) {
        let n = self.rows.len() as u64;
        match self.stage {
            Stage::Asking | Stage::Saving(false) => self.asked.clone(),
            Stage::Saving(true) => (saving_words(self.kind, n), String::new()),
            Stage::Failed => {
                let failed = self.rows.iter().filter(|r| matches!(r.fate, Fate::Failed(_))).count() as u64;
                let saved = self.rows.iter().filter(|r| matches!(r.fate, Fate::Saved(_))).count() as u64;
                let open = still_open(self.leaving, self.app);
                // (After Stop, or with a row left for the next question,
                // "the other 2 were saved" would speak for documents
                // nobody tried: the first sentence alone.)
                let all_tried = self.rows.iter().all(Row::reported);
                let explanation = if saved > 0 && all_tried { format!("{open} {}", others_words(self.kind, saved)) } else { open };
                (failed_words(self.kind, failed), explanation)
            }
        }
    }

    /// The bar under a save that takes time: which document of how many,
    /// and how much of them all is written where every size is known.
    fn bar(&self) -> Element {
        let n = self.rows.len();
        let label = crate::tr!("{} of {}", (self.current + 1).min(n), n);
        let sizes: Option<Vec<u64>> = self.rows.iter().map(|r| r.doc.bytes).collect();
        let bar = match sizes.filter(|s| s.iter().sum::<u64>() > 0) {
            Some(sizes) => {
                let all: u64 = sizes.iter().sum();
                let written: u64 = self.rows.iter().zip(&sizes).map(|(r, &size)| if r.ended() { size } else { r.wrote.min(size) }).sum();
                StatusBar::new(written as f32 / all as f32).label(label).trailing(crate::tr!("{} of {}", format_size(written), format_size(all)))
            }
            // (A save of unknown size counts as far as it has said.)
            None => {
                let ended = self.rows.iter().filter(|r| r.ended()).count() as f32;
                let under_way = self.rows.iter().find(|r| r.fate == Fate::Saving).map_or(0.0, |r| r.done);
                StatusBar::new((ended + under_way) / n as f32).label(label)
            }
        };
        bar.color(style::neutral_bar(&theme::palette())).bar_height(8.0).into_element()
    }
}

/// A file's or a folder's name as the question draws it: on one line
/// ([`style::one_line`]), a line break in it one space.
fn label(path: &Path) -> String {
    style::one_line(&places::label(path)).into_owned()
}

/// `pattern` ("→ {}", "Saved as {}") with `name` in its place, in `ink`:
/// the pattern's own words whole and the name, where the row is too
/// narrow, cut in its middle with its ending whole, as a file's name is.
fn with_name(pattern: &str, name: &str, ink: Hsla) -> Element {
    let (before, after) = pattern.split_once("{}").unwrap_or((pattern, ""));
    let (before, after, name) = (SharedString::from(before.to_owned()), SharedString::from(after.to_owned()), SharedString::from(name.to_owned()));
    let key = style::key((&before, &name, &after, style::ink_key(Some(ink))));
    canvas(move |g, b| {
        let font = style::ui_font(FontWeight::NORMAL);
        let size = style::PLAIN_SIZE;
        let y = b.center().y;
        let mut x = b.left();
        let after_w = style::text_width(after.clone(), size, font.clone());
        if !before.is_empty() {
            x = style::label(g, x, y, style::Align::Left, before.clone(), size, font.clone(), ink).right();
        }
        let room = (b.right() - x - after_w).max(px(0.0));
        x = style::label_fit_name(g, x, y, style::Align::Left, name.clone(), size, font.clone(), ink, room).right();
        if !after.is_empty() {
            style::label(g, x, y, style::Align::Left, after.clone(), size, font, ink);
        }
    })
    .paint_key(key)
    .w_full()
    .min_w_0()
    .h(px(m::LIST_ROW))
    .into_element()
}

/// A row as agents read it: the document's name, and beside it where it
/// goes or what became of it, whole, whatever the drawing cuts.
fn told(name: SharedString, value: SharedString) -> Element {
    canvas(move |g, b| g.agent(agent::Node { role: "Row", name: Some(name.clone()), value: Some(value.clone()).filter(|v| !v.is_empty()), bounds: b, enabled: true, ..Default::default() }))
        .absolute()
        .inset_0()
        .into_element()
}

impl View for SaveAllQuestion {
    type Message = SaveAllMessage;

    fn window_closing(&mut self, _cx: &mut Cx<Self>) {
        self.tells.closed();
    }

    fn message(&mut self, message: SaveAllMessage, cx: &mut Cx<Self>) {
        match message {
            SaveAllMessage::Choose(choice) => self.choose(choice, cx),
            SaveAllMessage::Halt => match self.stage {
                Stage::Asking => self.choose(Choice::Cancel, cx),
                Stage::Saving(_) => self.choose(Choice::Stop, cx),
                Stage::Failed => {}
            },
            SaveAllMessage::ShowSaving => {
                if self.stage == Stage::Saving(false) {
                    self.stage = Stage::Saving(true);
                    cx.invalidate();
                }
            }
            SaveAllMessage::Wrote(id, bytes) => {
                let shown = self.stage == Stage::Saving(true);
                if let Some(row) = self.saving(id) {
                    row.wrote = bytes;
                    if shown {
                        cx.invalidate();
                    }
                }
            }
            SaveAllMessage::Progress(id, done) => {
                let shown = self.stage == Stage::Saving(true);
                if let Some(row) = self.saving(id) {
                    row.done = done;
                    if shown {
                        cx.invalidate();
                    }
                }
            }
            SaveAllMessage::Saved(id, at) => {
                if let Some(row) = self.saving(id) {
                    row.fate = Fate::Saved(at);
                    self.next(cx);
                }
            }
            SaveAllMessage::FailedAs(id, reason) => {
                if let Some(row) = self.saving(id) {
                    row.fate = Fate::Failed(reason);
                    self.next(cx);
                }
            }
            SaveAllMessage::Left(id) => {
                if let Some(row) = self.saving(id) {
                    row.fate = Fate::Left;
                    self.next(cx);
                }
            }
        }
    }

    /// Its close box: Cancel while it asks, Stop while it saves (it stays
    /// until the save under way has answered), and gone once it has said
    /// what failed.
    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        match self.stage {
            Stage::Asking => {
                if !std::mem::replace(&mut self.done, true) {
                    self.tell(SaveAllEvent::Done(SaveAllAnswer::Cancelled));
                }
                true
            }
            Stage::Saving(_) => {
                self.choose(Choice::Stop, cx);
                false
            }
            Stage::Failed => true,
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let stopping = self.stop.is_set();
        // (Each as wide as the widest of the three it asks with, whatever
        // it shows now: the window keeps its width as its buttons change.)
        let each = alert_button_width(&[tr("Cancel"), tr("Don’t Save"), tr("Save All")]);
        let button = |label: &'static str, choice: Choice, default: bool, enabled: bool| {
            Button::new(label).min_width(each).default(default).enabled(enabled).on_click(cx.msg(SaveAllMessage::Choose(choice))).into_element()
        };
        let buttons = match self.stage {
            Stage::Asking => vec![button("Cancel", Choice::Cancel, false, true), button("Don’t Save", Choice::DontSave, false, true), button("Save All", Choice::SaveAll, true, true)],
            // (Pressed, and not yet a moment gone: the same three, at rest.)
            Stage::Saving(false) => vec![button("Cancel", Choice::Cancel, false, false), button("Don’t Save", Choice::DontSave, false, false), button("Save All", Choice::SaveAll, true, false)],
            Stage::Saving(true) => vec![button("Stop", Choice::Stop, true, !stopping)],
            Stage::Failed => vec![button("OK", Choice::Ok, true, true)],
        };

        // A warning or a reason for a failed save can take several lines.
        // Keep the buttons in view as the list grows.
        let rows = self.shown().into_iter().map(|(r, goes)| self.row(r, goes));
        let inside = div().w_full().flex().flex_col().px(px(m::CELL_INSET)).children(rows);
        let list = div().w_full().max_h(px(LIST_HEIGHT)).flex().flex_col().child(ScrollView::new(&self.scroll).grows().auto_hide(true).background(p.list_background).child(inside));

        let (question, explanation) = self.words();
        let said: Element = if explanation.is_empty() {
            div().relative().w_full().line_height(olo_interface::relative(style::LINE_HEIGHT)).font_weight(FontWeight::BOLD).child(question).into_element()
        } else {
            message(format!("{question}\n\n{explanation}"))
        };
        let icon = match self.stage {
            Stage::Asking | Stage::Saving(false) => "warning",
            Stage::Saving(true) => "info",
            Stage::Failed => "stop",
        };
        let mut frame = AlertFrame::new(icon).child(div().w_full().mt(px(-MESSAGE_RISE)).child(said)).child(div().h(px(m::SPACING)).flex_shrink_0()).child(list);
        if self.stage == Stage::Saving(true) {
            frame = frame.child(div().h(px(m::SPACING)).flex_shrink_0()).child(self.bar());
        }
        div()
            .size_full()
            .max_h(px(crate::screen_room()))
            .track_focus(&self.focus)
            // Escape takes the answer that changes nothing: Cancel, Stop,
            // or OK once it has said what failed.
            .on_key_down(cx.listener(|q: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    let choice = match q.stage {
                        Stage::Asking => Choice::Cancel,
                        Stage::Saving(_) => Choice::Stop,
                        Stage::Failed => Choice::Ok,
                    };
                    q.choose(choice, cx);
                    cx.stop_propagation();
                }
            }))
            .child(frame.child(div().h(px(m::WINDOW_INSET)).flex_shrink_0()).child(alert_buttons(buttons)).child(div().h(px(DEFAULT_RING)).flex_shrink_0()))
    }
}

#[cfg(test)]
#[cfg(feature = "lint")]
mod tests {
    use std::sync::{
        Mutex, OnceLock,
        mpsc::{self, Receiver},
    };

    use olo_app::{Looper, LooperHandle};
    use olo_interface::{MouseButton, WindowCx};
    use olo_kit_base::commands::UiNode;

    use super::*;
    use crate::lint::{self, Lint, assert_clean};

    /// Ends a test whose window never answers; no test waits this long.
    const HANG_GUARD: Duration = lint::DRAWN_GUARD;
    /// A wait before the window says it is saving that no test reaches:
    /// for what it shows while a save is held and hasn't said so yet.
    const NEVER_SHOWN: Duration = Duration::from_secs(3600);

    #[test]
    fn a_save_error_keeps_the_file_name_but_omits_the_system_number() {
        let file = Path::new("/home/ada/Documents/Notes (os error 13)");
        let denied = FailureWords::file_error(file, file, &io::Error::from_raw_os_error(libc::EACCES));
        assert!(denied.contains("Notes (os error 13)"), "{denied}");
        let error = io::Error::from_raw_os_error(libc::EMFILE);
        let why = FailureWords::file_error(file, file, &error);
        let reason = error.to_string();
        let words = reason.strip_suffix(&format!(" (os error {})", libc::EMFILE)).unwrap();
        assert_eq!(why, crate::tr!("It couldn’t be written ({}).", words));
    }

    /// Whether `test` goes on in this program, its words English: the
    /// words it reads are. Under another `$OLO_LANGUAGE` it runs again as a
    /// program of its own in English, and this one checks that it passed.
    fn in_english(test: &str) -> bool {
        let named = std::env::var_os("OLO_LANGUAGE").unwrap_or_default();
        named.is_empty()
            || named == "en"
            || lint::own_program_with(&format!("widgets::alert::save_all::tests::{test}"), |child| {
                child.env("OLO_LANGUAGE", "en");
            })
            .is_none()
    }

    fn in_place(id: u64, path: &str) -> UnsavedDoc {
        let path = PathBuf::from(path);
        UnsavedDoc { id, name: places::label(&path).into(), goes: Goes::InPlace(path), bytes: Some(4096) }
    }

    fn new_file(id: u64, name: &str, path: &str) -> UnsavedDoc {
        UnsavedDoc { id, name: name.to_owned().into(), goes: Goes::NewFile(path.into()), bytes: Some(4096) }
    }

    const NOTES: &str = "/home/ada/Documents/Notes for the Week.txt";
    const LETTER: &str = "/home/ada/Desktop/Letter to the Council.txt";

    fn documents() -> Option<SaveFolder> {
        Some(SaveFolder { dir: "/home/ada/Documents".into(), missing: None })
    }

    /// Two documents with files and, between them, one that never had one.
    fn three() -> SaveAll {
        SaveAll {
            app: "StyledEdit",
            leaving: Leaving::Quitting,
            kind: Kind::Documents,
            docs: vec![in_place(1, NOTES), new_file(2, "Untitled", "/home/ada/Documents/Untitled.md"), in_place(3, LETTER)],
            folder: documents(),
            note: None,
        }
    }

    /// The looper the test's question tells, as an app's own would be.
    fn app_looper() -> LooperHandle {
        static APP: OnceLock<LooperHandle> = OnceLock::new();
        APP.get_or_init(|| Looper::spawn("test-app", |_| {})).clone()
    }

    /// The question asked, and what it tells its app.
    fn ask(ask: SaveAll) -> (WindowHandle<SaveAllQuestion>, Receiver<SaveAllEvent>) {
        let (tx, rx) = mpsc::channel();
        let app = Messenger::new(app_looper(), move |_, event| {
            let _ = tx.send(event);
        });
        (ask_to_save_all(ask, app), rx)
    }

    /// The question asked, its window saying it is saving only after
    /// `shows_after`.
    fn ask_after(ask: SaveAll, shows_after: Duration) -> (WindowHandle<SaveAllQuestion>, Receiver<SaveAllEvent>) {
        let (tx, rx) = mpsc::channel();
        let app = Messenger::new(app_looper(), move |_, event| {
            let _ = tx.send(event);
        });
        let mut asked = Asked::new(ask);
        asked.shows_after = shows_after;
        (asked.open(app), rx)
    }

    /// Waits for the window's own timer to have it say it is saving.
    fn until_saving_shown(window: &WindowHandle<SaveAllQuestion>) {
        lint::until_drawn(window, "the window to say it is saving", |q, _| q.stage == Stage::Saving(true));
    }

    fn next(events: &Receiver<SaveAllEvent>) -> SaveAllEvent {
        events.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the question to tell its app")
    }

    /// The document the question asks to have saved next.
    fn save(events: &Receiver<SaveAllEvent>) -> Report {
        match next(events) {
            SaveAllEvent::Save(report) => report,
            SaveAllEvent::Done(answer) => panic!("the question ended as {answer:?} where it was to ask for a save"),
            SaveAllEvent::Closed => panic!("the question's window went where it was to ask for a save"),
        }
    }

    /// How the question ended.
    fn done(events: &Receiver<SaveAllEvent>) -> SaveAllAnswer {
        match next(events) {
            SaveAllEvent::Done(answer) => answer,
            SaveAllEvent::Save(report) => panic!("the question asked to save document {} where it was to end", report.id()),
            SaveAllEvent::Closed => panic!("the question's window went with no answer"),
        }
    }

    /// What the window shows, as agents read it, once it has taken
    /// everything sent to it so far.
    fn shown(window: &WindowHandle<SaveAllQuestion>) -> Vec<UiNode> {
        lint::settle(window);
        lint::drawn(window, |cx| crate::agent::tree(cx).nodes)
    }

    fn rows(nodes: &[UiNode]) -> Vec<(String, String)> {
        nodes.iter().filter(|n| n.role == "Row").map(|n| (n.name.clone().unwrap_or_default(), n.value.clone().unwrap_or_default())).collect()
    }

    fn buttons(nodes: &[UiNode]) -> Vec<(String, bool)> {
        nodes.iter().filter(|n| n.role == "Button").map(|n| (n.name.clone().unwrap_or_default(), n.enabled)).collect()
    }

    fn says(nodes: &[UiNode], text: &str) -> bool {
        nodes.iter().any(|n| n.name.as_deref() == Some(text))
    }

    /// Something asked of the headless display from the window's looper,
    /// waited for until the display has put it on the looper's queue.
    fn queued(window: &WindowHandle<SaveAllQuestion>, ask: impl FnOnce(&mut WindowCx) -> Receiver<()> + Send + 'static) {
        lint::on(window, ask).expect("the window answers").recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the display to take the input");
    }

    /// Presses the button named `name`, found where agents find it, as a
    /// person would: the pointer there, the button down and up.
    fn press(window: &WindowHandle<SaveAllQuestion>, name: &str) {
        let nodes = shown(window);
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no button named {name} among {:?}", buttons(&nodes)));
        assert!(button.enabled, "{name} can’t be pressed");
        let at = point(px(button.x + button.width / 2.0), px(button.y + button.height / 2.0));
        queued(window, move |cx| cx.headless_move(at, None, Default::default()));
        for down in [true, false] {
            queued(window, move |cx| cx.headless_button(at, MouseButton::Left, down));
        }
    }

    /// The question reads the same to an agent as to a person: each
    /// unsaved document with where it goes, a new file's whole name after
    /// its arrow. Save All, pressed by name, asks for one document at a
    /// time in the list's order, each only after the one before it
    /// answered, with the buttons at rest meanwhile. Held past the moment
    /// the window waits before it says so (its own timer), the saves are
    /// reported on each row with Stop. The answer names the new file as
    /// it came to be, for the app's notification.
    #[test]
    fn save_all_saves_each_document_in_turn_and_says_so_when_it_takes_time() {
        if !in_english("save_all_saves_each_document_in_turn_and_says_so_when_it_takes_time") {
            return;
        }
        let _lint = Lint::new();
        let (window, events) = ask_after(three(), NEVER_SHOWN);
        let asking = shown(&window);
        assert!(says(&asking, "Save changes to 3 documents before quitting?"), "{asking:?}");
        assert!(says(&asking, "The one that was never saved goes to Documents under the name shown. Your changes will be lost if you don’t save them."), "{asking:?}");
        assert_eq!(rows(&asking), [("Notes for the Week.txt".into(), "Documents".into()), ("Untitled".into(), "→ Untitled.md".into()), ("Letter to the Council.txt".into(), "Desktop".into())]);
        assert_eq!(buttons(&asking), [("Cancel".into(), true), ("Don’t Save".into(), true), ("Save All".into(), true)]);

        press(&window, "Save All");
        let first = save(&events);
        assert_eq!(first.id(), 1);
        // Pressed, and its first save held before the window says so: the
        // same window, its buttons at rest, and no second save asked for.
        let held = shown(&window);
        assert_eq!(buttons(&held), [("Cancel".into(), false), ("Don’t Save".into(), false), ("Save All".into(), false)]);
        assert!(events.try_recv().is_err(), "a second save was asked for before the first answered");
        first.saved(NOTES.into());
        save(&events).saved("/home/ada/Documents/Untitled.md".into());
        save(&events).saved(LETTER.into());
        assert_eq!(done(&events), SaveAllAnswer::Saved { new_files: vec!["/home/ada/Documents/Untitled.md".into()] });

        // Held past `SAVING_SHOWS_AFTER`: the window says so by itself.
        let (window, events) = ask(three());
        press(&window, "Save All");
        let first = save(&events);
        until_saving_shown(&window);
        let saving = shown(&window);
        assert!(says(&saving, "Saving 3 documents…"), "{saving:?}");
        assert_eq!(rows(&saving), [("Notes for the Week.txt".into(), "Saving…".into()), ("Untitled".into(), String::new()), ("Letter to the Council.txt".into(), String::new())]);
        assert_eq!(buttons(&saving), [("Stop".into(), true)]);
        let bar = saving.iter().find(|n| n.role == "ProgressBar").expect("a bar says how far the saves are");
        assert_eq!(bar.name.as_deref(), Some("1 of 3"));

        first.saved(NOTES.into());
        let second = save(&events);
        assert_eq!(second.id(), 2);
        // Its name was taken meanwhile, so its app saved it under the next.
        second.saved("/home/ada/Documents/Untitled 2.md".into());
        let third = save(&events);
        assert_eq!(third.id(), 3);
        assert_eq!(rows(&shown(&window)), [("Notes for the Week.txt".into(), "Saved".into()), ("Untitled".into(), "Saved".into()), ("Letter to the Council.txt".into(), "Saving…".into())]);
        third.saved(LETTER.into());
        assert_eq!(done(&events), SaveAllAnswer::Saved { new_files: vec!["/home/ada/Documents/Untitled 2.md".into()] });
    }

    /// A save that fails doesn't stop the ones after it, and the answer
    /// is Failed, on which an app closes nothing: answered Saved, the app
    /// would close a document whose changes are in no file. The window
    /// stays as the report, what failed first with why, and a new file
    /// that was made says the name it was made under.
    #[test]
    fn a_failed_save_does_not_stop_the_rest_and_is_never_answered_as_saved() {
        if !in_english("a_failed_save_does_not_stop_the_rest_and_is_never_answered_as_saved") {
            return;
        }
        let _lint = Lint::new();
        let mut ask_four = three();
        ask_four.docs.push(new_file(4, "Untitled 2", "/home/ada/Documents/Untitled 2.md"));
        let (window, events) = ask(ask_four);
        press(&window, "Save All");
        save(&events).saved(NOTES.into());
        save(&events).failed(Path::new("/home/ada/Documents"), &io::Error::from(io::ErrorKind::PermissionDenied));
        let third = save(&events);
        assert_eq!(third.id(), 3, "the document after the one that failed is still tried");
        third.failed_because(Reason::ChangedOutside);
        save(&events).saved("/home/ada/Documents/Untitled 3.md".into());
        assert_eq!(done(&events), SaveAllAnswer::Failed { new_files: vec!["/home/ada/Documents/Untitled 3.md".into()] });

        let report = shown(&window);
        assert!(says(&report, "2 documents couldn’t be saved."), "{report:?}");
        assert!(says(&report, "StyledEdit is still open, and nothing was closed. The other 2 documents were saved."), "{report:?}");
        assert_eq!(
            rows(&report),
            [
                ("Untitled".into(), "Not saved: You don’t have permission to save in “Documents”.".into()),
                ("Letter to the Council.txt".into(), "Not saved: “Letter to the Council.txt” changed outside this window.".into()),
                ("Notes for the Week.txt".into(), "Saved".into()),
                ("Untitled 2".into(), "Saved as Untitled 3.md".into()),
            ]
        );
        assert_eq!(buttons(&report), [("OK".into(), true)]);
        window.close();
    }

    /// Names and folders with line breaks in them (a file can be called
    /// so) are drawn on one line, each break a space, asking and in the
    /// report, and agents read them as drawn. Before, a line break reached
    /// a one-line label and stopped the window as it drew.
    #[test]
    fn names_with_line_breaks_are_drawn_on_one_line() {
        if !in_english("names_with_line_breaks_are_drawn_on_one_line") {
            return;
        }
        let _lint = Lint::new();
        let copy = "/home/ada/Holiday\nPhotos/First\nSecond copy.png";
        let ask_three = SaveAll {
            app: "Viewer",
            leaving: Leaving::Quitting,
            kind: Kind::Files,
            docs: vec![
                in_place(1, "/home/ada/Holiday\nPhotos/First\nSecond.png"),
                UnsavedDoc { id: 2, name: "Carriage\rReturn.png".into(), goes: Goes::Beside(copy.into()), bytes: Some(4096) },
                new_file(3, "Untitled", "/home/ada/Line\r\nBreak/Untitled.png"),
            ],
            folder: Some(SaveFolder { dir: "/home/ada/Line\r\nBreak".into(), missing: None }),
            note: None,
        };
        let (window, events) = ask(ask_three);
        let asked = shown(&window);
        assert_eq!(
            rows(&asked),
            [("First Second.png".into(), "Holiday Photos".into()), ("Carriage Return.png".into(), "→ First Second copy.png".into()), ("Untitled".into(), "→ Untitled.png".into())]
        );
        press(&window, "Save All");
        save(&events).failed(Path::new("/home/ada/Holiday\nPhotos/First\nSecond.png"), &io::Error::from(io::ErrorKind::StorageFull));
        save(&events).saved(copy.into());
        save(&events).saved("/home/ada/Line\r\nBreak/Untitled.png".into());
        assert!(matches!(done(&events), SaveAllAnswer::Failed { .. }));
        let report = shown(&window);
        assert_eq!(
            rows(&report),
            [
                ("First Second.png".into(), "Not saved: There isn’t enough room on the disk for “First Second.png”.".into()),
                ("Carriage Return.png".into(), "Saved as First Second copy.png".into()),
                ("Untitled".into(), "Saved as Untitled.png".into()),
            ]
        );
        window.close();
    }

    /// Stop tells the writer through its report and starts no other save.
    /// The save under way still answers for itself, and the run ends
    /// there. With nothing failed the question ends as Stopped, on which
    /// an app closes nothing. With a row failed before Stop, the report
    /// is shown, and it speaks only for the rows that were tried.
    #[test]
    fn stop_starts_no_other_save_and_still_reports_what_failed() {
        if !in_english("stop_starts_no_other_save_and_still_reports_what_failed") {
            return;
        }
        let _lint = Lint::new();
        let (window, events) = ask(three());
        press(&window, "Save All");
        let first = save(&events);
        until_saving_shown(&window);
        press(&window, "Stop");
        // (The press is on the window's queue, so what it shows next has
        // taken it.)
        assert_eq!(buttons(&shown(&window)), [("Stop".into(), false)]);
        assert!(first.stopped(), "the writer isn’t told to stop");
        first.left();
        assert_eq!(done(&events), SaveAllAnswer::Stopped { new_files: Vec::new() });

        let (window, events) = ask(three());
        press(&window, "Save All");
        save(&events).failed(Path::new(NOTES), &io::Error::from(io::ErrorKind::StorageFull));
        let second = save(&events);
        until_saving_shown(&window);
        press(&window, "Stop");
        assert_eq!(buttons(&shown(&window)), [("Stop".into(), false)]);
        assert!(second.stopped());
        second.saved("/home/ada/Documents/Untitled.md".into());
        assert_eq!(done(&events), SaveAllAnswer::Failed { new_files: vec!["/home/ada/Documents/Untitled.md".into()] });
        let report = shown(&window);
        assert!(says(&report, "StyledEdit is still open, and nothing was closed."), "{report:?}");
        assert_eq!(
            rows(&report),
            [("Notes for the Week.txt".into(), "Not saved: There isn’t enough room on the disk for “Notes for the Week.txt”.".into()), ("Untitled".into(), "Saved as Untitled.md".into())],
            "the third, never tried, is left out"
        );
        window.close();
    }

    #[test]
    fn a_short_screen_keeps_ok_visible_beside_wrapped_save_failures() {
        let mut scratch = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("save-report-")).path();
            child.env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).env("OLO_LANGUAGE", "en").current_dir(home);
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        lint::set_room_for_tests(Some(386.0));
        let docs = (1..=8).map(|id| UnsavedDoc { id, name: format!("Draft {id}").into(), goes: Goes::To("Drafts".into()), bytes: None }).collect();
        let (window, events) = ask_after(SaveAll { app: "Mail", kind: Kind::Messages, docs, folder: None, ..three() }, NEVER_SHOWN);
        lint::on(&window, |cx| cx.set_headless_scale(2.0));
        lint::until_drawn(&window, "the display scale", |_, cx| cx.scale_factor() == 2.0);
        press(&window, "Save All");
        for _ in 1..=8 {
            save(&events).failed_as("The mail server could not store this draft because the account is out of space. Make room in the account and try again.");
        }
        assert!(matches!(done(&events), SaveAllAnswer::Failed { .. }));
        let ok = |nodes: &[UiNode]| nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("OK")).map(|n| (n.y, n.height));
        let first = shown(&window);
        let height = lint::drawn(&window, |cx| f32::from(cx.viewport_size().height));
        assert!(ok(&first).is_some_and(|(y, h)| y >= 0.0 && y + h <= height), "OK is at {:?} in a {height} pt window", ok(&first));
        let start = first.iter().find(|n| n.role == "Row" && n.name.as_deref() == Some("Draft 1")).unwrap();
        let at = point(px(start.x + start.width / 2.0), px(start.y + start.height / 2.0));
        queued(&window, move |cx| cx.headless_wheel(at, point(px(0.0), px(10_000.0))));
        let last = shown(&window);
        let end = last.iter().find(|n| n.role == "Row" && n.name.as_deref() == Some("Draft 8")).unwrap();
        assert!(end.y >= 0.0 && end.y + end.height <= ok(&first).unwrap().0);
        assert_eq!(ok(&last), ok(&first));
        press(&window, "OK");
        assert!(matches!(next(&events), SaveAllEvent::Closed));
    }

    /// The failure report opens at its top, where what failed is listed,
    /// wherever the person had scrolled the run to: kept there, a long
    /// run's report would open on rows that were saved, with the failure
    /// out of sight.
    #[test]
    fn the_failure_report_opens_at_its_top_where_the_failures_are() {
        if !in_english("the_failure_report_opens_at_its_top_where_the_failures_are") {
            return;
        }
        let _lint = Lint::new();
        let docs = (1..=20).map(|id| new_file(id, &format!("Untitled {id}"), &format!("/home/ada/Documents/Untitled {id}.md"))).collect();
        let (window, events) = ask(SaveAll { docs, ..three() });
        press(&window, "Save All");
        let mut report = save(&events);
        until_saving_shown(&window);
        // Scrolled to the end of the list with the wheel, as a person
        // watching the run would.
        let nodes = shown(&window);
        let row = nodes.iter().find(|n| n.role == "Row").expect("rows");
        let at = point(px(row.x + row.width / 2.0), px(row.y + row.height / 2.0));
        queued(&window, move |cx| cx.headless_wheel(at, point(px(0.0), px(10_000.0))));
        let bar = |nodes: &[UiNode]| nodes.iter().find(|n| n.role == "ScrollBar").and_then(|n| n.value.clone());
        assert_eq!(bar(&shown(&window)).as_deref(), Some("1.00"), "scrolled to the end");
        for id in 1..20 {
            report.saved(format!("/home/ada/Documents/Untitled {id}.md").into());
            report = save(&events);
        }
        report.failed(Path::new("/home/ada/Documents"), &io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(matches!(done(&events), SaveAllAnswer::Failed { .. }));
        let shown = shown(&window);
        assert_eq!(rows(&shown)[0].0, "Untitled 20", "what failed is listed first");
        assert_eq!(bar(&shown).as_deref(), Some("0.00"), "the report opens at its top");
        window.close();
    }

    /// Each way out of the question answers as it is named. Swapped, a
    /// Cancel would discard every document.
    #[test]
    fn cancel_escape_and_dont_save_answer_as_they_are_named() {
        if !in_english("cancel_escape_and_dont_save_answer_as_they_are_named") {
            return;
        }
        let _lint = Lint::new();
        for (button, answer) in [("Cancel", SaveAllAnswer::Cancelled), ("Don’t Save", SaveAllAnswer::DontSave)] {
            let (window, events) = ask(three());
            press(&window, button);
            assert_eq!(done(&events), answer, "{button}");
        }
        let (window, events) = ask(three());
        shown(&window);
        queued(&window, |cx| cx.headless_key("escape"));
        assert_eq!(done(&events), SaveAllAnswer::Cancelled, "Escape");
    }

    /// The question in each of its states, as a window of the app's: a
    /// state driven through the messages an app's saves send it. Worded
    /// here, as an app words it on a worker, never on the window's looper.
    fn state(lint: &mut Lint, what: &str, ask: SaveAll, steps: Vec<SaveAllMessage>) {
        let asked = Asked::new(ask);
        // (Each save held open, as a writer would: a report let go of says
        // its row was left, and the run would go on to its end and close
        // the window before it is looked at. Let go of once looked at.)
        let held = Arc::new(Mutex::new(Vec::new()));
        let found = lint.window(&asked.options(), {
            let held = held.clone();
            move |cx| {
                let held = held.clone();
                let app = Messenger::new(app_looper(), move |_, event| {
                    if let SaveAllEvent::Save(report) = event {
                        held.lock().unwrap_or_else(|e| e.into_inner()).push(report);
                    }
                });
                let mut question = asked.clone().view(Tells { app, closed: false }, cx);
                for step in steps.clone() {
                    question.message(step, cx);
                }
                question
            }
        });
        held.lock().unwrap_or_else(|e| e.into_inner()).clear();
        assert_clean(what, &found);
    }

    #[test]
    fn ui_lint_the_question_about_several_documents_in_every_state() {
        let mut lint = Lint::new();
        let scratch = |ids: std::ops::RangeInclusive<u64>| ids.map(|id| new_file(id, &format!("Untitled {id}"), &format!("/home/ada/Documents/Untitled {id}.md"))).collect::<Vec<_>>();
        state(&mut lint, "asking about three documents", three(), vec![]);
        // The chosen folder gone: the longest explanation.
        let mut missing = three();
        missing.docs.extend(scratch(4..=5));
        missing.folder = Some(SaveFolder { dir: "/home/ada/Documents".into(), missing: Some("/run/media/ada/Scratch Disk".into()) });
        state(&mut lint, "asking with the chosen folder missing", missing, vec![]);
        // More documents than show at once: the list scrolls.
        let mut many = three();
        many.docs.extend(scratch(4..=12));
        state(&mut lint, "asking about twelve documents", many, vec![]);
        // A long name beside its file, cut in its middle with its type whole.
        let beside = SaveAll {
            docs: vec![
                in_place(1, NOTES),
                UnsavedDoc {
                    id: 2,
                    name: "Minutes of the residents’ association, November 2026.txt".into(),
                    goes: Goes::Beside("/home/ada/Documents/Minutes of the residents’ association, November 2026.rtf".into()),
                    bytes: None,
                },
            ],
            note: Some("StyledEdit can’t save 1 document in its own file, so it is saved beside the original as the Rich Text file shown.".into()),
            ..three()
        };
        state(&mut lint, "asking with a long name beside its file", beside, vec![]);
        let mail = SaveAll {
            app: "Mail",
            kind: Kind::Messages,
            docs: vec![
                UnsavedDoc { id: 1, name: "Minutes for Thursday".into(), goes: Goes::To("Drafts".into()), bytes: None },
                UnsavedDoc { id: 2, name: "New Message".into(), goes: Goes::To("Drafts".into()), bytes: None },
            ],
            folder: None,
            ..three()
        };
        state(&mut lint, "asking about two messages", mail, vec![]);
        let save_all = SaveAllMessage::Choose(Choice::SaveAll);
        state(&mut lint, "saving", three(), vec![save_all.clone(), SaveAllMessage::ShowSaving, SaveAllMessage::Saved(1, NOTES.into()), SaveAllMessage::Wrote(2, 1024)]);
        let not_allowed = Fault::NotAllowed.said(Path::new("/home/ada/Documents/Untitled.md"), Path::new("/home/ada/Documents"));
        state(
            &mut lint,
            "one of three failed",
            three(),
            vec![save_all.clone(), SaveAllMessage::Saved(1, NOTES.into()), SaveAllMessage::FailedAs(2, not_allowed), SaveAllMessage::Saved(3, LETTER.into())],
        );
        let two = SaveAll { docs: vec![in_place(1, NOTES), in_place(3, LETTER)], ..three() };
        let (no_room, changed) = (Fault::NoRoom.said(Path::new(NOTES), Path::new(NOTES)), Fault::Changed.said(Path::new(LETTER), Path::new(LETTER)));
        state(&mut lint, "every one failed", two, vec![save_all, SaveAllMessage::FailedAs(1, no_room), SaveAllMessage::FailedAs(3, changed)]);
    }
}
